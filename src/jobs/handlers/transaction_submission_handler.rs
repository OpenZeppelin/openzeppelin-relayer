//! Transaction submission handler for processing submission jobs.
//!
//! Handles the submission of prepared transactions to networks:
//! - Submits transactions to appropriate networks
//! - Handles different submission commands (Submit, Cancel, Resubmit)
//! - Updates transaction status after submission
//! - Enqueues status monitoring jobs
use actix_web::web::ThinData;
use chrono::Utc;
use eyre::{eyre, Result};
use std::future::Future;
use tracing::{debug, info, instrument};

use crate::{
    constants::{
        WORKER_TRANSACTION_CANCEL_RETRIES, WORKER_TRANSACTION_RESEND_RETRIES,
        WORKER_TRANSACTION_RESUBMIT_RETRIES, WORKER_TRANSACTION_SUBMIT_RETRIES,
    },
    domain::{
        get_relayer_transaction, get_transaction_by_id_on_primary, transaction::is_final_state,
        Transaction,
    },
    jobs::{handle_result, Job, TransactionCommand, TransactionSend},
    metrics::{observe_processing_time, STAGE_SUBMISSION_QUEUE_DWELL, STAGE_SUBMIT_DURATION},
    models::{
        ApiError, DefaultAppState, TransactionError, TransactionRepoModel, TransactionStatus,
    },
    observability::request_id::set_request_id,
    queues::{HandlerError, WorkerContext},
};

/// Attempts to store a cancellation when other writers keep winning.
const MAX_CANCEL_ATTEMPTS: usize = 3;

#[instrument(
    level = "info",
    skip(job, state, ctx),
    fields(
        request_id = ?job.request_id,
        job_id = %job.message_id,
        job_type = %job.job_type.to_string(),
        attempt = %ctx.attempt,
        tx_id = %job.data.transaction_id,
        relayer_id = %job.data.relayer_id,
        task_id = %ctx.task_id,
        command = ?job.data.command,
    )
)]
pub async fn transaction_submission_handler(
    job: Job<TransactionSend>,
    state: ThinData<DefaultAppState>,
    ctx: WorkerContext,
) -> Result<(), HandlerError> {
    if let Some(request_id) = job.request_id.clone() {
        set_request_id(request_id);
    }

    debug!(
        tx_id = %job.data.transaction_id,
        relayer_id = %job.data.relayer_id,
        "handling transaction submission"
    );

    let command = job.data.command.clone();
    let job_timestamp = job.timestamp.clone();
    let result = handle_request(job.data, &state, &job_timestamp).await;

    // Handle result with command-specific retry logic
    handle_result(
        result,
        &ctx,
        "Transaction Submission",
        get_max_retries(&command),
    )
}

/// Get max retry count based on command type
fn get_max_retries(command: &TransactionCommand) -> usize {
    match command {
        TransactionCommand::Submit => WORKER_TRANSACTION_SUBMIT_RETRIES,
        TransactionCommand::Resubmit => WORKER_TRANSACTION_RESUBMIT_RETRIES,
        TransactionCommand::Cancel { .. } => WORKER_TRANSACTION_CANCEL_RETRIES,
        TransactionCommand::Resend => WORKER_TRANSACTION_RESEND_RETRIES,
    }
}

/// Cancels `tx`, starting over from the stored record when another writer (such as
/// the status check) updated it first. Nothing else repeats a lost cancellation:
/// until it is stored, the record looks like any other pending transaction.
async fn cancel_with_retry<L, LF, C, CF>(
    mut tx: TransactionRepoModel,
    mut reload: L,
    mut cancel: C,
) -> Result<()>
where
    L: FnMut() -> LF,
    LF: Future<Output = Result<TransactionRepoModel, ApiError>>,
    C: FnMut(TransactionRepoModel) -> CF,
    CF: Future<Output = Result<TransactionRepoModel, TransactionError>>,
{
    for _ in 0..MAX_CANCEL_ATTEMPTS {
        // It can settle while the job is queued, and a transaction that is already
        // canceled must not get a second NOOP.
        if is_final_state(&tx.status)
            || tx.status == TransactionStatus::Mined
            || tx.is_canceled == Some(true)
        {
            info!(tx_id = %tx.id, status = ?tx.status, "nothing left to cancel");
            return Ok(());
        }
        match cancel(tx).await {
            Err(e) if e.is_concurrent_update_conflict() => tx = reload().await?,
            result => return result.map(|_| ()).map_err(Into::into),
        }
    }
    // Not reported as a conflict, because `handle_result` counts those as done.
    Err(eyre!(
        "transaction {} was not canceled: every attempt lost a concurrent update",
        tx.id
    ))
}

async fn handle_request(
    status_request: TransactionSend,
    state: &ThinData<DefaultAppState>,
    job_timestamp: &str,
) -> Result<()> {
    let relayer_transaction =
        get_relayer_transaction(status_request.relayer_id.clone(), state).await?;

    let transaction =
        get_transaction_by_id_on_primary(status_request.transaction_id, state).await?;

    // Capture transaction info for completion log
    let tx_id = transaction.id.clone();
    let relayer_id = transaction.relayer_id.clone();
    let network_type = transaction.network_type.to_string();
    let command = status_request.command.clone();

    // Measure submission queue dwell time using the Job's creation timestamp.
    // This is the time between when the submit job was enqueued (after prepare)
    // and when this handler starts processing it.
    if let Ok(enqueued_epoch) = job_timestamp.parse::<i64>() {
        let now_ms = Utc::now().timestamp_millis();
        let enqueued_ms = enqueued_epoch * 1000; // Job.timestamp is whole seconds
        let dwell_secs = (now_ms - enqueued_ms).max(0) as f64 / 1000.0;
        observe_processing_time(
            &relayer_id,
            &network_type,
            STAGE_SUBMISSION_QUEUE_DWELL,
            dwell_secs,
        );
    }

    debug!(
        tx_id = %transaction.id,
        relayer_id = %transaction.relayer_id,
        status = ?transaction.status,
        "loaded transaction for submission"
    );

    let submit_start = std::time::Instant::now();

    match status_request.command {
        TransactionCommand::Submit => {
            relayer_transaction.submit_transaction(transaction).await?;
        }
        TransactionCommand::Cancel { reason } => {
            info!(
                tx_id = %tx_id,
                relayer_id = %relayer_id,
                status_reason = %reason,
                "cancelling transaction"
            );
            cancel_with_retry(
                transaction,
                || get_transaction_by_id_on_primary(tx_id.clone(), state),
                |tx| relayer_transaction.cancel_transaction(tx),
            )
            .await?;
        }
        TransactionCommand::Resubmit => {
            debug!(
                tx_id = %tx_id,
                relayer_id = %relayer_id,
                "resubmitting transaction with updated parameters"
            );
            relayer_transaction
                .resubmit_transaction(transaction)
                .await?;
        }
        TransactionCommand::Resend => {
            debug!(
                tx_id = %tx_id,
                relayer_id = %relayer_id,
                "resending transaction"
            );
            relayer_transaction.submit_transaction(transaction).await?;
        }
    };

    let submit_duration = submit_start.elapsed().as_secs_f64();
    observe_processing_time(
        &relayer_id,
        &network_type,
        STAGE_SUBMIT_DURATION,
        submit_duration,
    );

    debug!(
        tx_id = %tx_id,
        relayer_id = %relayer_id,
        command = ?command,
        submit_duration_ms = submit_start.elapsed().as_millis(),
        "transaction submission completed"
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::mocks::mockutils::create_mock_transaction;
    use std::collections::HashMap;

    #[tokio::test]
    async fn test_submission_handler_job_validation() {
        // Create a job with Submit command
        let submit_job = TransactionSend::submit("tx123", "relayer-1");
        let job = Job::new(crate::jobs::JobType::TransactionSend, submit_job);

        // Validate the job data
        match job.data.command {
            TransactionCommand::Submit => {}
            _ => panic!("Expected Submit command"),
        }
        assert_eq!(job.data.transaction_id, "tx123");
        assert_eq!(job.data.relayer_id, "relayer-1");
        assert!(job.data.metadata.is_none());

        // Create a job with Cancel command
        let cancel_job = TransactionSend::cancel("tx123", "relayer-1", "user requested");
        let job = Job::new(crate::jobs::JobType::TransactionSend, cancel_job);

        // Validate the job data
        match job.data.command {
            TransactionCommand::Cancel { reason } => {
                assert_eq!(reason, "user requested");
            }
            _ => panic!("Expected Cancel command"),
        }
    }

    #[tokio::test]
    async fn test_submission_job_with_metadata() {
        // Create a job with metadata
        let mut metadata = HashMap::new();
        metadata.insert("gas_price".to_string(), "20000000000".to_string());

        let submit_job =
            TransactionSend::submit("tx123", "relayer-1").with_metadata(metadata.clone());

        // Validate the metadata
        assert!(submit_job.metadata.is_some());
        let job_metadata = submit_job.metadata.unwrap();
        assert_eq!(job_metadata.get("gas_price").unwrap(), "20000000000");
    }

    mod get_max_retries_tests {
        use super::*;

        #[test]
        fn test_submit_command_retries() {
            let command = TransactionCommand::Submit;
            let retries = get_max_retries(&command);

            assert_eq!(
                retries, WORKER_TRANSACTION_SUBMIT_RETRIES,
                "Submit command should use WORKER_TRANSACTION_SUBMIT_RETRIES"
            );
        }

        #[test]
        fn test_resubmit_command_retries() {
            let command = TransactionCommand::Resubmit;
            let retries = get_max_retries(&command);

            assert_eq!(
                retries, WORKER_TRANSACTION_RESUBMIT_RETRIES,
                "Resubmit command should use WORKER_TRANSACTION_RESUBMIT_RETRIES"
            );
        }

        #[test]
        fn test_cancel_command_retries() {
            let command = TransactionCommand::Cancel {
                reason: "test cancel".to_string(),
            };
            let retries = get_max_retries(&command);

            assert_eq!(
                retries, WORKER_TRANSACTION_CANCEL_RETRIES,
                "Cancel command should use WORKER_TRANSACTION_CANCEL_RETRIES"
            );
        }

        #[test]
        fn test_resend_command_retries() {
            let command = TransactionCommand::Resend;
            let retries = get_max_retries(&command);

            assert_eq!(
                retries, WORKER_TRANSACTION_RESEND_RETRIES,
                "Resend command should use WORKER_TRANSACTION_RESEND_RETRIES"
            );
        }
    }

    fn submitted_tx() -> TransactionRepoModel {
        TransactionRepoModel {
            status: TransactionStatus::Submitted,
            ..create_mock_transaction()
        }
    }

    /// Runs `cancel_with_retry` with a cancel that loses `conflicts` times.
    /// Returns the result and how often cancel was called.
    async fn cancel_after_conflicts(
        first: TransactionRepoModel,
        reloaded: TransactionRepoModel,
        conflicts: usize,
    ) -> (Result<()>, usize) {
        let calls = std::cell::Cell::new(0);
        let result = cancel_with_retry(
            first,
            || std::future::ready(Ok(reloaded.clone())),
            |tx| {
                calls.set(calls.get() + 1);
                std::future::ready(if calls.get() <= conflicts {
                    Err(TransactionError::ConcurrentUpdateConflict("lost".into()))
                } else {
                    Ok(tx)
                })
            },
        )
        .await;
        (result, calls.get())
    }

    #[tokio::test]
    async fn cancel_starts_over_after_losing_an_update() {
        let (result, calls) = cancel_after_conflicts(submitted_tx(), submitted_tx(), 1).await;
        assert!(result.is_ok());
        assert_eq!(calls, 2);
    }

    #[tokio::test]
    async fn cancel_stops_when_nothing_is_left_to_cancel() {
        let canceled = TransactionRepoModel {
            is_canceled: Some(true),
            ..submitted_tx()
        };
        let with_status = |status| TransactionRepoModel {
            status,
            ..submitted_tx()
        };
        for settled in [
            canceled,
            with_status(TransactionStatus::Mined),
            with_status(TransactionStatus::Confirmed),
        ] {
            let (result, calls) = cancel_after_conflicts(settled.clone(), settled.clone(), 0).await;
            assert!(result.is_ok());
            assert_eq!(calls, 0);

            let (result, calls) = cancel_after_conflicts(submitted_tx(), settled, 1).await;
            assert!(result.is_ok());
            assert_eq!(calls, 1);
        }
    }

    #[tokio::test]
    async fn cancel_that_keeps_losing_is_reported_as_a_failure() {
        let (result, calls) =
            cancel_after_conflicts(submitted_tx(), submitted_tx(), usize::MAX).await;
        assert_eq!(calls, MAX_CANCEL_ATTEMPTS);
        let ctx = WorkerContext::new(0, "test-task".into());
        let handled = handle_result(result, &ctx, "test_job", WORKER_TRANSACTION_CANCEL_RETRIES);
        assert!(matches!(handled, Err(HandlerError::Abort(_))));
    }
}
