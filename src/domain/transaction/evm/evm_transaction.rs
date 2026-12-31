//! This module defines the `EvmRelayerTransaction` struct and its associated
//! functionality for handling Ethereum Virtual Machine (EVM) transactions.
//! It includes methods for preparing, submitting, handling status, and
//! managing notifications for transactions. The module leverages various
//! services and repositories to perform these operations asynchronously.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use eyre::Result;
use std::sync::Arc;
use tracing::{debug, error, info, warn};

use crate::{
    constants::{
        matches_known_transaction, ALREADY_SUBMITTED_PATTERNS, ARBITRUM_ONE_CHAIN_ID,
        DEFAULT_EVM_GAS_LIMIT_ESTIMATION, DEFAULT_EVM_INCLUDE_REVERT_DATA,
        DEFAULT_EVM_STATUS_CHECK_RETRY_DELAY_SECONDS, DEFAULT_GAS_LIMIT,
        EVM_MIN_AGE_FOR_RESUBMIT_SECONDS, GAS_LIMIT_BUFFER_MULTIPLIER, MAXIMUM_TX_PAYLOADS,
        MAX_NONCE_TOO_HIGH_RETRIES, NONCE_TOO_HIGH_PATTERNS,
    },
    domain::{
        evm::{has_signed_payload, is_noop, is_reprice_net_due, is_unsent, timestamp_not_before},
        transaction::{
            evm::{
                ensure_status, ensure_status_one_of, is_transaction_valid, PriceCalculator,
                PriceCalculatorTrait,
            },
            Transaction,
        },
        EvmTransactionValidationError, EvmTransactionValidator,
    },
    jobs::{
        JobProducer, JobProducerTrait, RelayerHealthCheck, StatusCheckContext, TransactionSend,
        TransactionStatusCheck,
    },
    models::{
        produce_transaction_update_notification_payload, EvmNetwork, EvmTransactionData,
        NetworkRepoModel, NetworkTransactionData, NetworkTransactionRequest, NetworkType,
        RelayerEvmPolicy, RelayerRepoModel, TransactionError, TransactionMetadata,
        TransactionRepoModel, TransactionStatus, TransactionUpdateRequest,
    },
    repositories::{
        NetworkRepository, NetworkRepositoryStorage, RelayerRepository, RelayerRepositoryStorage,
        Repository, TransactionCounterRepositoryStorage, TransactionCounterTrait,
        TransactionRepository, TransactionRepositoryStorage,
    },
    services::{
        gas::evm_gas_price::EvmGasPriceService,
        provider::{EvmProvider, EvmProviderTrait, ProviderError},
        signer::{EvmSigner, Signer},
    },
    utils::calculate_scheduled_timestamp,
};

use super::{status::truncate_revert_hex, PriceParams};

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(super) struct GasEstimationError(String);

/// A nonce error does not grant a new gas refresh. Preserve the marker
/// until this candidate is reconciled, even across restarts.
fn nonce_error_reason(tx: &TransactionRepoModel, message: String) -> Option<String> {
    (tx.status_reason.as_deref() != Some(super::NOOP_REFRESHED)).then_some(message)
}

/// Upper bound (in characters) on the provider error text kept from a failed gas
/// estimate. The text is controlled by the RPC and ends up in `status_reason`.
const MAX_ESTIMATION_ERROR_LEN: usize = 1024;

/// Describes a failed gas estimate, with the revert data when there is any: for a
/// custom Solidity error the message is often only "execution reverted".
fn describe_estimation_error(error: &ProviderError, include_revert_data: bool) -> String {
    let message: String = error
        .to_string()
        .chars()
        .take(MAX_ESTIMATION_ERROR_LEN)
        .collect();
    let revert_data = match error {
        ProviderError::RpcErrorCode {
            data: Some(serde_json::Value::String(data)),
            ..
        } if include_revert_data => data
            .strip_prefix("0x")
            .filter(|hex| !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(|_| truncate_revert_hex(data)),
        _ => None,
    };
    match revert_data {
        Some(data) => format!("Failed to estimate gas: {message} (revert_data: {data})"),
        None => format!("Failed to estimate gas: {message}"),
    }
}

/// Only a typed, non-transient node rejection permits an immediate reprice.
enum StoredSendOutcome {
    Accepted,
    Known,
    Rejected(ProviderError),
    NoAnswer(Option<ProviderError>),
    RefreshNoop,
    Held,
}

impl StoredSendOutcome {
    fn finish(self, tx: TransactionRepoModel) -> Result<TransactionRepoModel, TransactionError> {
        match self {
            Self::Rejected(e) | Self::NoAnswer(Some(e)) => Err(e.into()),
            _ => Ok(tx),
        }
    }
}

/// Metadata key that triggers nonce reconciliation in the status checker.
/// Written by `schedule_nonce_recovery_status_check`, read by `handle_status_impl`.
/// The value carries the `SubmissionErrorKind` that caused the trigger.
pub(super) const TX_NONCE_RECONCILE_TRIGGER: &str = "tx_nonce_reconcile_trigger";

/// Classifies submission/resubmission RPC errors for targeted handling.
///
/// Built on top of `ALREADY_SUBMITTED_PATTERNS` to stay aligned with the
/// provider-level retry classification in `is_non_retriable_transaction_rpc_message`.
///
/// Different nonce-related errors require different recovery strategies:
/// - `NonceTooLow`: The nonce was consumed (by us or externally) — needs reconciliation
/// - `AlreadyKnown`: The exact transaction is already in the mempool — safe to treat as submitted
/// - `ReplacementUnderpriced`: A tx with this nonce exists but our gas price is too low
/// - `Other`: Unrecognized error — propagate as-is
#[derive(Debug, Clone, PartialEq)]
pub(super) enum SubmissionErrorKind {
    NonceTooLow,
    AlreadyKnown,
    ReplacementUnderpriced,
    NonceTooHigh,
    Other(String),
}

#[allow(dead_code)]
pub struct EvmRelayerTransaction<P, RR, NR, TR, J, S, TCR, PC>
where
    P: EvmProviderTrait,
    RR: RelayerRepository + Repository<RelayerRepoModel, String> + Send + Sync + 'static,
    NR: NetworkRepository + Repository<NetworkRepoModel, String> + Send + Sync + 'static,
    TR: TransactionRepository + Repository<TransactionRepoModel, String> + Send + Sync + 'static,
    J: JobProducerTrait + Send + Sync + 'static,
    S: Signer + Send + Sync + 'static,
    TCR: TransactionCounterTrait + Send + Sync + 'static,
    PC: PriceCalculatorTrait,
{
    provider: P,
    relayer_repository: Arc<RR>,
    network_repository: Arc<NR>,
    transaction_repository: Arc<TR>,
    job_producer: Arc<J>,
    signer: S,
    relayer: RelayerRepoModel,
    transaction_counter_service: Arc<TCR>,
    price_calculator: PC,
}

#[allow(dead_code, clippy::too_many_arguments)]
impl<P, RR, NR, TR, J, S, TCR, PC> EvmRelayerTransaction<P, RR, NR, TR, J, S, TCR, PC>
where
    P: EvmProviderTrait,
    RR: RelayerRepository + Repository<RelayerRepoModel, String> + Send + Sync + 'static,
    NR: NetworkRepository + Repository<NetworkRepoModel, String> + Send + Sync + 'static,
    TR: TransactionRepository + Repository<TransactionRepoModel, String> + Send + Sync + 'static,
    J: JobProducerTrait + Send + Sync + 'static,
    S: Signer + Send + Sync + 'static,
    TCR: TransactionCounterTrait + Send + Sync + 'static,
    PC: PriceCalculatorTrait,
{
    /// Creates a new `EvmRelayerTransaction`.
    ///
    /// # Arguments
    ///
    /// * `relayer` - The relayer model.
    /// * `provider` - The EVM provider.
    /// * `relayer_repository` - Storage for relayer repository.
    /// * `transaction_repository` - Storage for transaction repository.
    /// * `transaction_counter_service` - Service for managing transaction counters.
    /// * `job_producer` - Producer for job queue.
    /// * `price_calculator` - Price calculator for gas price management.
    /// * `signer` - The EVM signer.
    ///
    /// # Returns
    ///
    /// A result containing the new `EvmRelayerTransaction` or a `TransactionError`.
    pub fn new(
        relayer: RelayerRepoModel,
        provider: P,
        relayer_repository: Arc<RR>,
        network_repository: Arc<NR>,
        transaction_repository: Arc<TR>,
        transaction_counter_service: Arc<TCR>,
        job_producer: Arc<J>,
        price_calculator: PC,
        signer: S,
    ) -> Result<Self, TransactionError> {
        Ok(Self {
            relayer,
            provider,
            relayer_repository,
            network_repository,
            transaction_repository,
            transaction_counter_service,
            job_producer,
            price_calculator,
            signer,
        })
    }

    /// Returns a reference to the provider.
    pub fn provider(&self) -> &P {
        &self.provider
    }

    /// Returns a reference to the relayer model.
    pub fn relayer(&self) -> &RelayerRepoModel {
        &self.relayer
    }

    /// Returns a reference to the network repository.
    pub fn network_repository(&self) -> &NR {
        &self.network_repository
    }

    /// Returns a reference to the job producer.
    pub fn job_producer(&self) -> &J {
        &self.job_producer
    }

    pub fn transaction_repository(&self) -> &TR {
        &self.transaction_repository
    }

    /// Release stored bytes before sending. Return the released version on rejection
    /// so a probe and its reprice share the same optimistic-write chain.
    async fn send_stored_payload(
        &self,
        tx: TransactionRepoModel,
    ) -> Result<(TransactionRepoModel, StoredSendOutcome), TransactionError> {
        let evm_tx_data = tx.network_data.get_evm_transaction_data()?;
        let Some(raw_tx) = evm_tx_data.raw.as_ref() else {
            return Ok((tx, StoredSendOutcome::NoAnswer(None)));
        };

        // Release before every send, including a resend of Submitted bytes.
        // Bytes saved by an older version can lack their hash; add it here.
        let hashes = evm_tx_data
            .hash
            .as_ref()
            .filter(|hash| !tx.hashes.contains(hash))
            .map(|hash| {
                let mut hashes = tx.hashes.clone();
                hashes.push(hash.clone());
                hashes
            });
        let tx = self
            .cas_update(
                &tx,
                TransactionUpdateRequest {
                    status: Some(TransactionStatus::Submitted),
                    hashes,
                    ..Default::default()
                },
            )
            .await?;
        let accepted = match self.provider.send_raw_transaction(raw_tx).await {
            Ok(_) => true,
            Err(e) if super::is_arbitrum_gas_rejection(evm_tx_data.chain_id, &e) => {
                let held = self.record_gas_rejection(&tx, &evm_tx_data, true).await?;
                let outcome = if super::refresh_required(&held) {
                    StoredSendOutcome::RefreshNoop
                } else {
                    StoredSendOutcome::Held
                };
                return Ok((held, outcome));
            }
            Err(e) => {
                let error_kind = Self::classify_submission_error(&e);

                match (&tx.status, &error_kind) {
                    // AlreadyKnown (any status): the saved payload is already in the
                    // mempool. Receipt checks determine which payload mined. This
                    // does not raise the count.
                    (_, SubmissionErrorKind::AlreadyKnown) => {
                        warn!(
                            tx_id = %tx.id,
                            error = %e,
                            error_kind = ?error_kind,
                            "transaction appears to be already submitted based on RPC error - treating as success"
                        );
                        false
                    }
                    // ReplacementUnderpriced (any status): another payload holds the
                    // nonce and the node refused these bytes. They stay unsent, so
                    // the caller reprices; receipt checks still find the other payload.
                    (_, SubmissionErrorKind::ReplacementUnderpriced) => {
                        warn!(
                            tx_id = %tx.id,
                            error = %e,
                            "node refused stored bytes as an underpriced replacement"
                        );
                        return Ok((tx, StoredSendOutcome::Rejected(e)));
                    }
                    // NonceTooLow (any status): the nonce was consumed, but we don't know
                    // by whom — could be our tx (retry after crash) or a different tx
                    // (multi-instance / external wallet). Schedule nonce recovery via the
                    // status checker, which will check receipts and on-chain nonce to
                    // determine the actual outcome.
                    (_, SubmissionErrorKind::NonceTooLow) => {
                        warn!(
                            tx_id = %tx.id,
                            status = ?tx.status,
                            error = %e,
                            error_kind = ?error_kind,
                            "nonce error during submission - scheduling nonce recovery"
                        );

                        // Persist status_reason so the error is visible
                        let reason = format!("Nonce error during submission: {error_kind:?}");
                        let update = TransactionUpdateRequest {
                            status_reason: nonce_error_reason(&tx, reason),
                            ..Default::default()
                        };
                        match self.cas_update(&tx, update).await {
                            Ok(_) => {}
                            Err(e) if e.is_concurrent_update_conflict() => return Err(e),
                            Err(update_err) => warn!(
                                tx_id = %tx.id,
                                error = %update_err,
                                "failed to persist status_reason for nonce error"
                            ),
                        }

                        // Schedule nonce recovery status check (best effort)
                        if let Err(schedule_err) = self
                            .schedule_nonce_recovery_status_check(&tx, &error_kind)
                            .await
                        {
                            error!(
                                tx_id = %tx.id,
                                error = %schedule_err,
                                "failed to schedule nonce recovery status check"
                            );
                        }

                        // Return Ok to prevent Dead Queue — status checker handles reconciliation
                        return Ok((tx, StoredSendOutcome::NoAnswer(None)));
                    }
                    // NonceTooHigh: transaction nonce is ahead of on-chain nonce.
                    // Could be transient (burst ordering) or persistent (counter drift).
                    // Track retries and escalate to nonce health job after threshold.
                    (_, SubmissionErrorKind::NonceTooHigh) => {
                        self.handle_nonce_too_high(&tx, "during submission").await?;
                        // Return Ok to prevent Dead Queue — status checker handles resubmission
                        return Ok((tx, StoredSendOutcome::NoAnswer(None)));
                    }
                    _ => {
                        // Only the codes nodes use for a refused transaction count as
                        // a rejection; any other error is not proof a node saw the bytes.
                        let outcome = if matches!(
                            e,
                            ProviderError::RpcErrorCode {
                                code: -32000 | -32003,
                                ..
                            }
                        ) && !e.is_transient()
                        {
                            StoredSendOutcome::Rejected(e)
                        } else {
                            StoredSendOutcome::NoAnswer(Some(e))
                        };
                        return Ok((tx, outcome));
                    }
                }
            }
        };

        let updated_tx = match self.record_send(&tx, accepted).await {
            Ok(tx) => tx,
            Err(e) if e.is_concurrent_update_conflict() => {
                // The bytes went out; the next nonce still needs its link.
                self.enqueue_next_nonce_submit(&tx).await;
                return Err(e);
            }
            Err(e) => {
                error!(
                    tx_id = %tx.id,
                    relayer_id = %tx.relayer_id,
                    error = %e,
                    "CRITICAL: transaction sent to blockchain but failed to update database - transaction may not be tracked correctly"
                );
                // Transaction is on-chain - don't propagate error to avoid wasteful retries
                // Return the original transaction data
                tx
            }
        };

        // Chained delivery (Arbitrum only): a successful broadcast may unblock the next nonce.
        self.enqueue_next_nonce_submit(&updated_tx).await;

        if let Err(e) = self.send_transaction_update_notification(&updated_tx).await {
            error!(
                tx_id = %updated_tx.id,
                relayer_id = %updated_tx.relayer_id,
                status = ?TransactionStatus::Submitted,
                error = %e,
                "sending transaction update notification failed after submit",
            );
        }

        Ok((
            updated_tx,
            if accepted {
                StoredSendOutcome::Accepted
            } else {
                StoredSendOutcome::Known
            },
        ))
    }
    /// Classifies a submission/resubmission error into a specific kind for targeted handling.
    ///
    /// Uses `ALREADY_SUBMITTED_PATTERNS` and `matches_known_transaction` from constants
    /// to stay aligned with `is_non_retriable_transaction_rpc_message` in `services::provider`.
    /// The patterns are grouped into finer-grained categories to enable different recovery
    /// strategies (e.g., NonceTooLow triggers reconciliation, AlreadyKnown is safe to ignore).
    fn classify_submission_error(error: &impl std::fmt::Display) -> SubmissionErrorKind {
        let original = error.to_string();
        let error_msg = original.to_lowercase();

        // Check against ALREADY_SUBMITTED_PATTERNS first — this is the canonical pattern list.
        // We classify each match into the appropriate SubmissionErrorKind.
        for pattern in ALREADY_SUBMITTED_PATTERNS {
            if error_msg.contains(pattern) {
                return match *pattern {
                    "nonce too low" | "nonce is too low" => SubmissionErrorKind::NonceTooLow,
                    "replacement transaction underpriced" => {
                        SubmissionErrorKind::ReplacementUnderpriced
                    }
                    // "already known", "same hash was already imported"
                    _ => SubmissionErrorKind::AlreadyKnown,
                };
            }
        }

        // Also check the special "known transaction" pattern (Besu) which isn't a simple
        // substring match — it needs to avoid matching "unknown transaction".
        if matches_known_transaction(&error_msg) {
            return SubmissionErrorKind::AlreadyKnown;
        }

        // Check for "nonce too high" patterns — kept separate from ALREADY_SUBMITTED_PATTERNS
        // because they require a different recovery strategy (retry then escalate vs reconcile).
        for pattern in NONCE_TOO_HIGH_PATTERNS {
            if error_msg.contains(pattern) {
                return SubmissionErrorKind::NonceTooHigh;
            }
        }

        SubmissionErrorKind::Other(original)
    }

    /// Checks if a provider error indicates the transaction was already submitted to the blockchain.
    /// Delegates to `classify_submission_error` which uses `ALREADY_SUBMITTED_PATTERNS`.
    fn is_already_submitted_error(error: &impl std::fmt::Display) -> bool {
        matches!(
            Self::classify_submission_error(error),
            SubmissionErrorKind::NonceTooLow
                | SubmissionErrorKind::AlreadyKnown
                | SubmissionErrorKind::ReplacementUnderpriced
        )
    }

    /// Helper method to schedule a transaction status check job.
    ///
    /// Optionally attaches metadata (e.g., nonce recovery hints) to the job.
    pub(super) async fn schedule_status_check(
        &self,
        tx: &TransactionRepoModel,
        delay_seconds: Option<i64>,
        metadata: Option<std::collections::HashMap<String, String>>,
    ) -> Result<(), TransactionError> {
        let delay = delay_seconds.map(calculate_scheduled_timestamp);
        let status_check_retry_delay_seconds = self.status_check_retry_delay_seconds(&tx.id).await;
        let mut job = TransactionStatusCheck::new(&tx.id, &tx.relayer_id, NetworkType::Evm)
            .with_status_check_retry_delay_seconds(status_check_retry_delay_seconds);
        if let Some(meta) = metadata {
            job = job.with_metadata(meta);
        }
        self.job_producer()
            .produce_check_transaction_status_job(job, delay)
            .await
            .map_err(|e| {
                TransactionError::UnexpectedError(format!("Failed to schedule status check: {e}"))
            })
    }

    /// Save the full signed payload before it can be sent. A lost version sends nothing.
    async fn save_signed_payload(
        &self,
        tx: &TransactionRepoModel,
        data: EvmTransactionData,
        status: Option<TransactionStatus>,
    ) -> Result<TransactionRepoModel, TransactionError> {
        if data.raw.is_none() {
            return Err(TransactionError::InvalidType(
                "Raw transaction data is missing".into(),
            ));
        }
        let hash = data.hash.as_ref().ok_or_else(|| {
            TransactionError::InvalidType("Signed transaction hash is missing".into())
        })?;
        let mut hashes = tx.hashes.clone();
        if !hashes.contains(hash) {
            hashes.push(hash.clone());
        }
        self.cas_update(
            tx,
            TransactionUpdateRequest {
                network_data: Some(NetworkTransactionData::Evm(data)),
                hashes: Some(hashes),
                status_reason: super::refresh_required(tx).then(|| super::NOOP_REFRESHED.into()),
                // Later than the stored send, whatever this clock reads: the new
                // bytes must look unsent.
                priced_at: Some(timestamp_not_before(
                    tx.sent_at.as_deref(),
                    chrono::Duration::milliseconds(1),
                )),
                status,
                ..Default::default()
            },
        )
        .await
    }

    /// Keep send evidence guarded so it cannot mark a newer payload as sent.
    async fn record_send(
        &self,
        tx: &TransactionRepoModel,
        accepted: bool,
    ) -> Result<TransactionRepoModel, TransactionError> {
        let mut metadata = tx.metadata.clone().unwrap_or_default();
        metadata.nonce_too_high_retries = 0;
        if accepted {
            metadata.accepted_sends = metadata.accepted_sends.saturating_add(1);
        }
        self.cas_update(
            tx,
            TransactionUpdateRequest {
                status: Some(TransactionStatus::Submitted),
                // Not before the stored price, whatever this clock reads: the sent
                // bytes must not look unsent.
                sent_at: Some(timestamp_not_before(
                    tx.priced_at.as_deref(),
                    chrono::Duration::zero(),
                )),
                metadata: Some(metadata),
                ..Default::default()
            },
        )
        .await
    }

    /// Best effort: a lookup failure must not block scheduling the check.
    ///
    /// Resolves by the relayer's network name, not by chain id like the checks in
    /// `status.rs`: two networks can share a chain id with different timing, and the
    /// relayer's network is the one whose config applies.
    async fn status_check_retry_delay_seconds(&self, tx_id: &str) -> u64 {
        let network = match self
            .network_repository()
            .get_by_name(NetworkType::Evm, &self.relayer.network)
            .await
        {
            Ok(Some(model)) => EvmNetwork::try_from(model).map_err(|e| e.to_string()),
            Ok(None) => Err("network not found".to_string()),
            Err(e) => Err(e.to_string()),
        };
        match network {
            Ok(network) => network.status_check_retry_delay_seconds(),
            Err(reason) => {
                warn!(
                    tx_id = %tx_id,
                    network = %self.relayer.network,
                    reason = %reason,
                    "network lookup failed; status check keeps default backoff"
                );
                DEFAULT_EVM_STATUS_CHECK_RETRY_DELAY_SECONDS
            }
        }
    }

    /// Schedules a status check with nonce recovery metadata for immediate execution.
    ///
    /// This is used when a nonce-related error occurs during submission. The metadata
    /// signals the status checker to perform nonce reconciliation. Queue retries preserve
    /// the metadata, so reconciliation may run again after a transient failure.
    pub(super) async fn schedule_nonce_recovery_status_check(
        &self,
        tx: &TransactionRepoModel,
        error_kind: &SubmissionErrorKind,
    ) -> Result<(), TransactionError> {
        let mut metadata = std::collections::HashMap::new();
        metadata.insert(
            TX_NONCE_RECONCILE_TRIGGER.to_string(),
            format!("{error_kind:?}"),
        );
        self.schedule_status_check(tx, None, Some(metadata)).await
    }

    /// Schedules a targeted nonce health job for this transaction's relayer.
    ///
    /// Called when "nonce too high" retries are exhausted, indicating a persistent
    /// counter drift rather than transient burst ordering. The health job will
    /// detect and fill nonce gaps with NOOPs.
    pub(super) async fn schedule_relayer_nonce_health_job(
        &self,
        tx: &TransactionRepoModel,
    ) -> Result<(), TransactionError> {
        // Include the tx nonce as a hint so resolve_nonce_gaps can extend
        // its scan range even if the counter was reset below this nonce.
        let nonce_hint = tx
            .network_data
            .get_evm_transaction_data()
            .ok()
            .and_then(|d| d.nonce);
        let job = match nonce_hint {
            Some(nonce) => RelayerHealthCheck::nonce_health_with_hint(tx.relayer_id.clone(), nonce),
            None => RelayerHealthCheck::nonce_health(tx.relayer_id.clone()),
        };

        self.job_producer()
            .produce_relayer_health_check_job(job, None)
            .await
            .map_err(|e| {
                TransactionError::UnexpectedError(format!(
                    "Failed to schedule nonce health check: {e}"
                ))
            })
    }

    /// Handles a "nonce too high" error by incrementing the retry counter and
    /// escalating to a nonce health job after the threshold.
    pub(super) async fn handle_nonce_too_high(
        &self,
        tx: &TransactionRepoModel,
        context: &str,
    ) -> Result<(), TransactionError> {
        let retry_count = tx
            .metadata
            .as_ref()
            .map(|m| m.nonce_too_high_retries)
            .unwrap_or(0);

        let new_count = retry_count + 1;

        // Persist incremented counter + status_reason on tx metadata
        let update = TransactionUpdateRequest {
            metadata: Some(TransactionMetadata {
                nonce_too_high_retries: new_count,
                ..tx.metadata.clone().unwrap_or_default()
            }),
            status_reason: nonce_error_reason(tx, format!("Nonce too high (attempt {new_count})")),
            ..Default::default()
        };
        match self.cas_update(tx, update).await {
            Ok(_) => {}
            Err(e) if e.is_concurrent_update_conflict() => return Err(e),
            // A transient store error must not skip the escalation below.
            Err(e) => warn!(
                tx_id = %tx.id,
                error = %e,
                "failed to persist nonce_too_high_retries metadata {context}"
            ),
        }

        if new_count >= MAX_NONCE_TOO_HIGH_RETRIES {
            warn!(
                tx_id = %tx.id,
                "nonce too high after {} attempts {context}, scheduling nonce health check",
                new_count
            );
            if let Err(schedule_err) = self.schedule_relayer_nonce_health_job(tx).await {
                error!(
                    tx_id = %tx.id,
                    error = %schedule_err,
                    "failed to schedule nonce health check {context}"
                );
            }
        } else {
            warn!(
                tx_id = %tx.id,
                "nonce too high {context} (attempt {}/{}), status checker will retry",
                new_count,
                MAX_NONCE_TOO_HIGH_RETRIES
            );
        }
        Ok(())
    }

    /// Returns `true` when the relayer's network is tagged Arbitrum. A failed lookup
    /// returns `false`, so the default (non-Arbitrum) behaviour applies.
    ///
    /// Resolves by the relayer's network name, not by chain id: two network entries
    /// can share a chain id with different tags.
    pub(super) async fn is_arbitrum_network(&self, tx: &TransactionRepoModel) -> bool {
        let network = match self
            .network_repository
            .get_by_name(NetworkType::Evm, &self.relayer.network)
            .await
        {
            Ok(Some(model)) => EvmNetwork::try_from(model).ok(),
            Ok(None) => None,
            Err(e) => {
                warn!(tx_id = %tx.id, error = %e, "failed to load network; assuming non-Arbitrum");
                None
            }
        };
        network.is_some_and(|n| n.is_arbitrum())
    }

    /// Arbitrum chained delivery (no-op on other networks): after a successful broadcast
    /// at nonce N, enqueue delivery of a tx at N+1 whose current bytes no node has
    /// accepted (`is_unsent`): a never-sent `Sent` tx, or a `Submitted` tx released
    /// for a send that failed. A jammed region then drains at job+RPC latency instead
    /// of one tx per resubmit cycle. Best-effort: failures only log, and the status
    /// checker remains the fallback driver.
    ///
    /// The successor is linked only when it shows it is stuck: a recorded
    /// nonce-too-high, or a nonce assigned (`priced_at`) longer ago than the resubmit
    /// age floor. An unsent tx may just have its first submit job queued, and Nitro
    /// answers a duplicate send of an already-sequenced tx with "nonce too low",
    /// which triggers nonce recovery on a healthy tx. A NOOP
    /// successor gets a resubmit job, which signs it; an expired non-NOOP successor
    /// is left to the status checker, which replaces it with a NOOP.
    pub(super) async fn enqueue_next_nonce_submit(&self, tx: &TransactionRepoModel) {
        let Ok(evm_data) = tx.network_data.get_evm_transaction_data() else {
            return;
        };
        let Some(nonce) = evm_data.nonce else {
            return;
        };
        if !self.is_arbitrum_network(tx).await {
            return;
        }

        let counter = match self
            .transaction_counter_service
            .get(&self.relayer.id, &self.relayer.address)
            .await
        {
            Ok(Some(counter)) => counter,
            Ok(None) => return,
            Err(e) => {
                debug!(tx_id = %tx.id, error = %e, "chain link: failed to read nonce counter");
                return;
            }
        };

        // The counter is the next unallocated nonce — no successor exists at N+1.
        if counter <= nonce + 1 {
            return;
        }

        let next_tx = match self
            .transaction_repository
            .find_by_nonce(&tx.relayer_id, nonce + 1)
            .await
        {
            Ok(Some(next_tx))
                if matches!(
                    next_tx.status,
                    TransactionStatus::Sent | TransactionStatus::Submitted
                ) && is_unsent(&next_tx).unwrap_or(false) =>
            {
                next_tx
            }
            Ok(_) => return,
            Err(e) => {
                debug!(tx_id = %tx.id, error = %e, "chain link: find_by_nonce lookup failed");
                return;
            }
        };
        let Ok(next_data) = next_tx.network_data.get_evm_transaction_data() else {
            return;
        };

        let nonce_too_high_seen = next_tx
            .metadata
            .as_ref()
            .is_some_and(|m| m.nonce_too_high_retries > 0);
        // Age since the nonce was assigned (`priced_at`), not since creation: a tx can
        // wait in Pending far longer than its submit job. A signing retry can still
        // make a just-signed tx look old; that residual duplicate is tolerated.
        let priced_at = next_tx.priced_at.as_deref().unwrap_or(&next_tx.created_at);
        let old_enough = DateTime::parse_from_rfc3339(priced_at).is_ok_and(|t| {
            Utc::now().signed_duration_since(t)
                >= chrono::Duration::seconds(EVM_MIN_AGE_FOR_RESUBMIT_SECONDS)
        });
        if !nonce_too_high_seen && !old_enough {
            debug!(
                next_tx_id = %next_tx.id,
                "chain link: successor may still have its first submit queued; skipping"
            );
            return;
        }

        let enqueued = if is_noop(&next_data) {
            info!(
                relayer_id = %tx.relayer_id,
                next_nonce = nonce + 1,
                next_tx_id = %next_tx.id,
                "drain chain advanced: enqueueing resubmit for NOOP at next nonce"
            );
            self.send_transaction_resubmit_job(&next_tx).await
        } else if !is_transaction_valid(&next_tx.created_at, &next_tx.valid_until) {
            debug!(
                next_tx_id = %next_tx.id,
                "chain link: successor expired; status checker will replace it with a NOOP"
            );
            return;
        } else {
            info!(
                relayer_id = %tx.relayer_id,
                next_nonce = nonce + 1,
                next_tx_id = %next_tx.id,
                "drain chain advanced: enqueueing submit for next nonce"
            );
            self.send_transaction_submit_job(&next_tx).await
        };
        if let Err(e) = enqueued {
            warn!(
                tx_id = %next_tx.id,
                error = %e,
                "chain link: failed to enqueue delivery job for next nonce"
            );
        }
    }

    /// Helper method to produce a submit transaction job.
    pub(super) async fn send_transaction_submit_job(
        &self,
        tx: &TransactionRepoModel,
    ) -> Result<(), TransactionError> {
        debug!(
            tx_id = %tx.id,
            relayer_id = %tx.relayer_id,
            "enqueueing submit transaction job"
        );
        let job = TransactionSend::submit(tx.id.clone(), tx.relayer_id.clone());

        self.job_producer()
            .produce_submit_transaction_job(job, None)
            .await
            .map_err(|e| {
                TransactionError::UnexpectedError(format!("Failed to produce submit job: {e}"))
            })
    }

    /// Helper method to produce a resubmit transaction job.
    pub(super) async fn send_transaction_resubmit_job(
        &self,
        tx: &TransactionRepoModel,
    ) -> Result<(), TransactionError> {
        debug!(
            tx_id = %tx.id,
            relayer_id = %tx.relayer_id,
            "enqueueing resubmit transaction job"
        );
        let job = TransactionSend::resubmit(tx.id.clone(), tx.relayer_id.clone());

        self.job_producer()
            .produce_submit_transaction_job(job, None)
            .await
            .map_err(|e| {
                TransactionError::UnexpectedError(format!("Failed to produce resubmit job: {e}"))
            })
    }

    /// Helper method to produce a resend transaction job.
    pub(super) async fn send_transaction_resend_job(
        &self,
        tx: &TransactionRepoModel,
    ) -> Result<(), TransactionError> {
        debug!(
            tx_id = %tx.id,
            relayer_id = %tx.relayer_id,
            "enqueueing resend transaction job"
        );
        let job = TransactionSend::resend(tx.id.clone(), tx.relayer_id.clone());

        self.job_producer()
            .produce_submit_transaction_job(job, None)
            .await
            .map_err(|e| {
                TransactionError::UnexpectedError(format!("Failed to produce resend job: {e}"))
            })
    }

    /// Helper method to produce a transaction request (prepare) job.
    pub(super) async fn send_transaction_request_job(
        &self,
        tx: &TransactionRepoModel,
    ) -> Result<(), TransactionError> {
        use crate::jobs::TransactionRequest;

        let job = TransactionRequest::new(tx.id.clone(), tx.relayer_id.clone());

        self.job_producer()
            .produce_transaction_request_job(job, None)
            .await
            .map_err(|e| {
                TransactionError::UnexpectedError(format!("Failed to produce request job: {e}"))
            })
    }

    /// Stop stale writers before they can schedule work or send notifications.
    pub(super) async fn cas_update(
        &self,
        tx: &TransactionRepoModel,
        update: TransactionUpdateRequest,
    ) -> Result<TransactionRepoModel, TransactionError> {
        let updated = match self
            .transaction_repository()
            .partial_update_if_version(tx.id.clone(), tx.version, update)
            .await
        {
            Ok(updated) => updated,
            Err(e @ crate::models::RepositoryError::ConcurrentUpdateConflict(_)) => {
                // A write that applied can still report a conflict if its reply
                // was lost and another write followed before the retry.
                // Heal from the stored record so a final write still frees its nonce.
                // Best effort: the caller must still see the conflict.
                match self
                    .transaction_repository()
                    .get_by_id_on_primary(tx.id.clone())
                    .await
                {
                    Ok(stored) => self.heal_unused_nonce(&stored).await,
                    Err(read_err) => warn!(
                        tx_id = %tx.id,
                        error = %read_err,
                        "failed to read transaction after a version conflict"
                    ),
                }
                return Err(e.into());
            }
            Err(e) => return Err(e.into()),
        };
        self.heal_unused_nonce(&updated).await;
        Ok(updated)
    }

    /// Queues the nonce heal for a final record that holds an unused nonce.
    /// The write already applied, so an enqueue failure is logged, not returned.
    async fn heal_unused_nonce(&self, tx: &TransactionRepoModel) {
        if !holds_unused_nonce(tx) {
            return;
        }
        // A failed gap filler must not immediately enqueue its own replacement
        // while funds are low. A later blocked request can request a debounced scan.
        if tx.status == TransactionStatus::Failed
            && tx.noop_count.is_some()
            && tx.is_canceled != Some(true)
            && matches!(&tx.network_data, NetworkTransactionData::Evm(data) if is_noop(data))
        {
            return;
        }
        if let Err(e) = self.schedule_relayer_nonce_health_job(tx).await {
            error!(
                tx_id = %tx.id,
                relayer_id = %tx.relayer_id,
                error = %e,
                "failed to queue nonce heal for a final transaction"
            );
        }
    }

    /// Updates a transaction's status, optionally including a status reason.
    pub(super) async fn update_transaction_status(
        &self,
        tx: TransactionRepoModel,
        new_status: TransactionStatus,
        status_reason: Option<String>,
    ) -> Result<TransactionRepoModel, TransactionError> {
        let confirmed_at = if new_status == TransactionStatus::Confirmed {
            Some(Utc::now().to_rfc3339())
        } else {
            None
        };

        let update_request = TransactionUpdateRequest {
            status: Some(new_status),
            confirmed_at,
            status_reason,
            ..Default::default()
        };

        let updated_tx = self.cas_update(&tx, update_request).await?;

        if let Err(e) = self.send_transaction_update_notification(&updated_tx).await {
            error!(
                tx_id = %updated_tx.id,
                status = ?updated_tx.status,
                "sending transaction update notification failed: {:?}",
                e
            );
        }
        Ok(updated_tx)
    }

    /// Sends a transaction update notification if a notification ID is configured.
    ///
    /// This is a best-effort operation that logs errors but does not propagate them,
    /// as notification failures should not affect the transaction lifecycle.
    pub(super) async fn send_transaction_update_notification(
        &self,
        tx: &TransactionRepoModel,
    ) -> Result<(), eyre::Report> {
        if let Some(notification_id) = &self.relayer().notification_id {
            self.job_producer()
                .produce_send_notification_job(
                    produce_transaction_update_notification_payload(notification_id, tx),
                    None,
                )
                .await?;
        }
        Ok(())
    }

    /// Marks a transaction as failed with a reason, updates it, sends notification, and returns the updated transaction.
    ///
    /// This is a common pattern used when a transaction should be marked as failed.
    ///
    /// # Arguments
    ///
    /// * `tx` - The transaction to mark as failed
    /// * `reason` - The reason for the failure
    /// * `error_context` - Context string for error logging (e.g., "gas limit exceeds block gas limit")
    ///
    /// # Returns
    ///
    /// The updated transaction with Failed status
    async fn mark_transaction_as_failed(
        &self,
        tx: &TransactionRepoModel,
        reason: String,
        error_context: &str,
    ) -> Result<TransactionRepoModel, TransactionError> {
        let update = TransactionUpdateRequest {
            status: Some(TransactionStatus::Failed),
            status_reason: Some(reason.clone()),
            ..Default::default()
        };

        let updated_tx = self.cas_update(tx, update).await?;

        if let Err(e) = self.send_transaction_update_notification(&updated_tx).await {
            error!(
                tx_id = %updated_tx.id,
                status = ?TransactionStatus::Failed,
                "sending transaction update notification failed for {}: {:?}",
                error_context,
                e
            );
        }

        Ok(updated_tx)
    }

    /// Validates that the relayer has sufficient balance for the transaction.
    ///
    /// # Arguments
    ///
    /// * `total_cost` - The total cost of the transaction (gas + value)
    ///
    /// # Returns
    ///
    /// A `Result` indicating success or a `TransactionError`.
    /// - Returns `InsufficientBalance` only when balance is truly insufficient (permanent failure)
    /// - Returns `UnexpectedError` for RPC/network issues (retryable)
    async fn ensure_sufficient_balance(
        &self,
        total_cost: crate::models::U256,
    ) -> Result<(), TransactionError> {
        EvmTransactionValidator::validate_sufficient_relayer_balance(
            total_cost,
            &self.relayer().address,
            &self.relayer().policies.get_evm_policy(),
            &self.provider,
        )
        .await
        .map_err(|validation_error| match validation_error {
            // Only convert actual insufficient balance to permanent failure
            EvmTransactionValidationError::InsufficientBalance(msg) => {
                TransactionError::InsufficientBalance(msg)
            }
            // Provider errors are retryable (RPC down, timeout, etc.)
            EvmTransactionValidationError::ProviderError(msg) => {
                TransactionError::UnexpectedError(format!("Failed to check balance: {msg}"))
            }
            // Validation errors are also retryable
            EvmTransactionValidationError::ValidationError(msg) => {
                TransactionError::UnexpectedError(format!("Balance validation error: {msg}"))
            }
        })
    }

    /// Check again at the worker boundary. A submit or resubmit job can
    /// already be queued when a status check puts a record on hold.
    async fn defer_arbitrum_send(
        &self,
        tx: &TransactionRepoModel,
        data: &EvmTransactionData,
    ) -> Result<bool, TransactionError> {
        if data.chain_id != ARBITRUM_ONE_CHAIN_ID {
            return Ok(false);
        }
        if super::receipt_only(tx, data)
            || (!is_noop(data) && !super::is_transaction_valid(&tx.created_at, &tx.valid_until))
        {
            return Ok(true);
        }
        let nonce = data.nonce.ok_or_else(|| {
            TransactionError::UnexpectedError(
                "Missing nonce for signed Arbitrum transaction".into(),
            )
        })?;
        let next = self
            .provider
            .get_transaction_count(&self.relayer.address)
            .await?;
        if nonce < next {
            self.schedule_nonce_recovery_status_check(tx, &SubmissionErrorKind::NonceTooLow)
                .await?;
        }
        Ok(nonce != next)
    }

    async fn arbitrum_fee_viable(&self, price: &PriceParams) -> Result<bool, TransactionError> {
        let block = self.provider.get_block_by_number().await?;
        let base = block
            .header
            .base_fee_per_gas
            .ok_or_else(|| TransactionError::UnexpectedError("Missing Arbitrum base fee".into()))?;
        Ok(price
            .max_fee_per_gas
            .or(price.gas_price)
            .is_some_and(|fee| {
                fee >= u128::from(base)
                    && fee
                        <= self
                            .relayer
                            .policies
                            .get_evm_policy()
                            .gas_price_cap
                            .unwrap_or(u128::MAX)
            }))
    }

    /// A rejection says nothing about older hashes at this nonce. Keep them
    /// visible to the receipt checker and never release the slot on this error.
    async fn record_gas_rejection(
        &self,
        tx: &TransactionRepoModel,
        data: &EvmTransactionData,
        allow_refresh: bool,
    ) -> Result<TransactionRepoModel, TransactionError> {
        let refresh = allow_refresh
            && is_noop(data)
            && tx.noop_count.unwrap_or_default() > 0
            && tx.hashes.len() <= 2 * MAXIMUM_TX_PAYLOADS
            && tx.status_reason.as_deref() != Some(super::NOOP_REFRESHED);
        let reason = if refresh {
            super::NOOP_REFRESH_REQUIRED
        } else {
            super::INTRINSIC_GAS_HOLD
        };
        warn!(tx_id = %tx.id, relayer_id = %tx.relayer_id, reason);
        self.cas_update(
            tx,
            TransactionUpdateRequest {
                status_reason: Some(reason.into()),
                ..Default::default()
            },
        )
        .await
    }

    fn can_use_plain_limit(data: &EvmTransactionData, limit: u64) -> bool {
        // Active 21k Arbitrum One NOOPs are receipt-only. Never create one.
        (data.chain_id != ARBITRUM_ONE_CHAIN_ID || limit > DEFAULT_GAS_LIMIT)
            && data.gas_limit.is_some_and(|current| limit < current)
    }

    /// A lower limit changes the total cost. Run every pricing and balance
    /// check again, including the minimum balance reserve, before signing.
    async fn checked_resubmission_price(
        &self,
        data: &EvmTransactionData,
    ) -> Result<Option<PriceParams>, TransactionError> {
        let arbitrum_one = data.chain_id == ARBITRUM_ONE_CHAIN_ID;
        let price = self
            .price_calculator
            .calculate_bumped_gas_price(data, self.relayer(), is_noop(data) && !arbitrum_one)
            .await?;
        if arbitrum_one && !self.arbitrum_fee_viable(&price).await? {
            return Ok(None);
        }
        if price.is_min_bumped != Some(true) {
            warn!(relayer_id = %self.relayer().id, price_params = ?price,
                "bumped gas price does not meet minimum requirement, skipping resubmission");
            return Ok(None);
        }
        self.ensure_sufficient_balance(price.total_cost).await?;
        Ok(Some(price))
    }

    /// Estimates the gas limit for a transaction.
    ///
    /// # Arguments
    ///
    /// * `evm_data` - The EVM transaction data.
    /// * `relayer_policy` - The relayer policy.
    ///
    pub(super) async fn estimate_tx_gas_limit(
        &self,
        evm_data: &EvmTransactionData,
        relayer_policy: &RelayerEvmPolicy,
    ) -> Result<u64, GasEstimationError> {
        if !relayer_policy
            .gas_limit_estimation
            .unwrap_or(DEFAULT_EVM_GAS_LIMIT_ESTIMATION)
        {
            warn!("gas limit estimation is disabled for relayer");
            return Err(GasEstimationError(
                "Gas limit estimation is disabled".to_string(),
            ));
        }

        let estimated_gas = self.provider.estimate_gas(evm_data).await.map_err(|e| {
            warn!(error = ?e, tx_data = ?evm_data, "failed to estimate gas");
            let include_revert_data = relayer_policy
                .include_revert_data
                .unwrap_or(DEFAULT_EVM_INCLUDE_REVERT_DATA);
            GasEstimationError(describe_estimation_error(&e, include_revert_data))
        })?;

        Ok(estimated_gas * GAS_LIMIT_BUFFER_MULTIPLIER / 100)
    }
}

#[async_trait]
impl<P, RR, NR, TR, J, S, TCR, PC> Transaction
    for EvmRelayerTransaction<P, RR, NR, TR, J, S, TCR, PC>
where
    P: EvmProviderTrait + Send + Sync + 'static,
    RR: RelayerRepository + Repository<RelayerRepoModel, String> + Send + Sync + 'static,
    NR: NetworkRepository + Repository<NetworkRepoModel, String> + Send + Sync + 'static,
    TR: TransactionRepository + Repository<TransactionRepoModel, String> + Send + Sync + 'static,
    J: JobProducerTrait + Send + Sync + 'static,
    S: Signer + Send + Sync + 'static,
    TCR: TransactionCounterTrait + Send + Sync + 'static,
    PC: PriceCalculatorTrait + Send + Sync + 'static,
{
    /// Prepares a transaction for submission.
    ///
    /// # Arguments
    ///
    /// * `tx` - The transaction model to prepare.
    ///
    /// # Returns
    ///
    /// A result containing the updated transaction model or a `TransactionError`.
    async fn prepare_transaction(
        &self,
        tx: TransactionRepoModel,
    ) -> Result<TransactionRepoModel, TransactionError> {
        debug!(
            tx_id = %tx.id,
            relayer_id = %tx.relayer_id,
            status = ?tx.status,
            "preparing transaction"
        );

        // If transaction is not in Pending status, return Ok to avoid wasteful retries
        // (e.g., if it's already Sent, Failed, or in another state)
        if let Err(e) = ensure_status(&tx, TransactionStatus::Pending, Some("prepare_transaction"))
        {
            warn!(
                tx_id = %tx.id,
                status = ?tx.status,
                error = %e,
                "transaction not in Pending status, skipping preparation"
            );
            return Ok(tx);
        }

        let mut evm_data = tx.network_data.get_evm_transaction_data()?;
        let relayer = self.relayer();

        // A queued gap filler can predate the current L1 data cost.
        let gap_filler = evm_data.chain_id == ARBITRUM_ONE_CHAIN_ID
            && tx.noop_count.unwrap_or_default() > 0
            && evm_data.nonce.is_some()
            && evm_data.raw.is_none()
            && evm_data.signature.is_none()
            && is_noop(&evm_data);
        let mut plain_limit = None;
        if gap_filler {
            let estimate = super::estimate_arbitrum_noop_gas(&self.provider, &evm_data).await?;
            evm_data.gas_limit = Some(estimate.buffered);
            plain_limit = Some(estimate.plain);
        } else if evm_data.gas_limit.is_none() {
            match self
                .estimate_tx_gas_limit(&evm_data, &relayer.policies.get_evm_policy())
                .await
            {
                Ok(estimated_gas_limit) => {
                    evm_data.gas_limit = Some(estimated_gas_limit);
                }
                Err(estimation_error) => {
                    // Nodes reject the estimate when the balance cannot cover the value, so
                    // check it here: this path never reaches the full balance check below.
                    // The value alone is a lower bound of the cost.
                    if let Err(balance_error @ TransactionError::InsufficientBalance(_)) =
                        self.ensure_sufficient_balance(evm_data.value).await
                    {
                        warn!(
                            tx_id = %tx.id,
                            relayer_id = %tx.relayer_id,
                            error = %balance_error,
                            "insufficient balance for transaction"
                        );
                        return self
                            .mark_transaction_as_failed(
                                &tx,
                                balance_error.to_string(),
                                "insufficient balance",
                            )
                            .await;
                    }

                    // A guessed limit can run out of gas on-chain, so fail the prepare step
                    // and let the job retry. This attempt assigns no nonce, but the record
                    // can hold one from an earlier attempt that failed to sign.
                    warn!(
                        tx_id = %tx.id,
                        relayer_id = %tx.relayer_id,
                        error = ?estimation_error,
                        "failed to estimate gas limit, will retry"
                    );
                    return Err(TransactionError::UnexpectedError(
                        estimation_error.to_string(),
                    ));
                }
            }
        } else {
            // do user gas limit validation against block gas limit
            let block = self.provider.get_block_by_number().await;
            if let Ok(block) = block {
                let block_gas_limit = block.header.gas_limit;
                if let Some(gas_limit) = evm_data.gas_limit {
                    if gas_limit > block_gas_limit {
                        let reason = format!(
                            "Transaction gas limit ({gas_limit}) exceeds block gas limit ({block_gas_limit})",
                        );
                        warn!(
                            tx_id = %tx.id,
                            tx_gas_limit = %gas_limit,
                            block_gas_limit = %block_gas_limit,
                            "transaction gas limit exceeds block gas limit"
                        );

                        let updated_tx = self
                            .mark_transaction_as_failed(
                                &tx,
                                reason,
                                "gas limit exceeds block gas limit",
                            )
                            .await?;
                        return Ok(updated_tx);
                    }
                }
            }
        }

        // A failed signing attempt can leave a reserved nonce and a stale quote.
        if evm_data.nonce.is_some() {
            clear_arbitrum_speed_quote(&mut evm_data);
        }
        let mut price_params: PriceParams = self
            .price_calculator
            .get_transaction_price_params(&evm_data, relayer)
            .await?;

        debug!(
            tx_id = %tx.id,
            relayer_id = %tx.relayer_id,
            gas_price = ?price_params.gas_price,
            "gas price"
        );

        // Validate the relayer has sufficient balance before consuming nonce and signing
        let mut balance_check = self
            .ensure_sufficient_balance(price_params.total_cost)
            .await;

        // `make_noop` buffers an Arbitrum NOOP's gas estimate. If the relayer cannot
        // afford the buffer, try the plain estimate. A user's self-transfer
        // can have the same shape, so require a recorded NOOP conversion.
        let mut noop_gas_limit = if gap_filler { evm_data.gas_limit } else { None };
        if matches!(balance_check, Err(TransactionError::InsufficientBalance(_)))
            && tx.noop_count.unwrap_or_default() > 0
            && is_noop(&evm_data)
            && (gap_filler || self.is_arbitrum_network(&tx).await)
        {
            let estimate = match plain_limit {
                Some(limit) => limit,
                None => {
                    super::estimate_arbitrum_noop_gas(&self.provider, &evm_data)
                        .await?
                        .plain
                }
            };
            if Self::can_use_plain_limit(&evm_data, estimate) {
                evm_data.gas_limit = Some(estimate);
                price_params = self
                    .price_calculator
                    .get_transaction_price_params(&evm_data, relayer)
                    .await?;
                balance_check = self
                    .ensure_sufficient_balance(price_params.total_cost)
                    .await;
                noop_gas_limit = Some(estimate);
            }
        }

        if let Err(balance_error) = balance_check {
            // Only mark as Failed for actual insufficient balance, not RPC errors
            match &balance_error {
                TransactionError::InsufficientBalance(_) => {
                    warn!(
                        tx_id = %tx.id,
                        relayer_id = %tx.relayer_id,
                        error = %balance_error,
                        "insufficient balance for transaction"
                    );

                    let updated_tx = self
                        .mark_transaction_as_failed(
                            &tx,
                            balance_error.to_string(),
                            "insufficient balance",
                        )
                        .await?;

                    // Return Ok since transaction is in final Failed state - no retry needed
                    return Ok(updated_tx);
                }
                // For RPC/provider errors, propagate without marking as Failed
                // This allows the handler to retry
                _ => {
                    debug!(error = %balance_error, "failed to check balance, will retry");
                    return Err(balance_error);
                }
            }
        }

        // Do not reserve a second slot behind an outstanding Arbitrum One nonce.
        // An already reserved slot must stay active while the fee is unusable.
        if evm_data.chain_id == ARBITRUM_ONE_CHAIN_ID
            && !self.arbitrum_fee_viable(&price_params).await?
        {
            if evm_data.nonce.is_some() {
                return Ok(tx);
            }
            return self
                .mark_transaction_as_failed(
                    &tx,
                    "Arbitrum gas price outside base fee and policy bounds".into(),
                    "unusable Arbitrum fee before nonce allocation",
                )
                .await;
        }

        // Re-read after RPC work to shorten the nonce allocation race.
        let snapshot_version = tx.version;
        let tx = self
            .transaction_repository
            .get_by_id_on_primary(tx.id.clone())
            .await?;
        if tx.status != TransactionStatus::Pending {
            return Ok(tx);
        }
        let mut fresh_evm_data = tx.network_data.get_evm_transaction_data()?;
        // A newer version means another writer changed the record (for example a
        // replace or another prepare), so the estimate above may be stale. Stop;
        // the status job re-prepares.
        if tx.version != snapshot_version {
            return Err(TransactionError::ConcurrentUpdateConflict(format!(
                "transaction {} changed during prepare",
                tx.id
            )));
        }
        fresh_evm_data.gas_limit = fresh_evm_data.gas_limit.or(evm_data.gas_limit);
        let evm_data = fresh_evm_data;

        // Check if transaction already has a nonce (recovery from failed signing attempt)
        let tx_with_nonce = if let Some(existing_nonce) = evm_data.nonce {
            debug!(
                nonce = existing_nonce,
                "transaction already has nonce assigned, reusing for retry"
            );
            // Retry flow: When reusing an existing nonce from a failed attempt, we intentionally
            // do NOT persist the fresh price_params (computed earlier) to the DB here. The DB may
            // temporarily hold stale price_params from the failed attempt. However, fresh price_params
            // are applied just before signing, ensuring the transaction uses
            // current gas prices.
            tx
        } else {
            // Balance validation passed, proceed to increment nonce
            let arbitrum_one = evm_data.chain_id == ARBITRUM_ONE_CHAIN_ID;
            let new_nonce = if arbitrum_one {
                let head = self
                    .provider
                    .get_transaction_count(&relayer.address)
                    .await?;
                if !self
                    .transaction_counter_service
                    .try_reserve_head(&relayer.id, &relayer.address, head)
                    .await?
                {
                    // A worker can stop between reservation and the presign write.
                    // Check the primary before requesting a scan. An existing
                    // owner must retain its slot, including receipt-only holds.
                    let owner = self
                        .transaction_repository()
                        .find_by_nonce_on_primary(&tx.relayer_id, head)
                        .await?;
                    if owner.as_ref().is_none_or(holds_unused_nonce) {
                        self.schedule_debounced_nonce_health(&tx).await?;
                    }
                    return Ok(tx);
                }
                head
            } else {
                self.transaction_counter_service
                    .get_and_increment(&relayer.id, &relayer.address)
                    .await
                    .map_err(|e| TransactionError::UnexpectedError(e.to_string()))?
            };

            debug!(nonce = new_nonce, "assigned new nonce to transaction");

            let updated_evm_data = evm_data
                .with_price_params(price_params.clone())
                .with_nonce(new_nonce);

            // Save transaction with nonce BEFORE signing
            // This ensures we can recover if signing fails (timeout, KMS error, etc.)
            let presign_update = TransactionUpdateRequest {
                network_data: Some(NetworkTransactionData::Evm(updated_evm_data.clone())),
                priced_at: Some(Utc::now().to_rfc3339()),
                ..Default::default()
            };

            match self.cas_update(&tx, presign_update).await {
                Err(e) if e.is_concurrent_update_conflict() || arbitrum_one => {
                    if e.is_concurrent_update_conflict() {
                        crate::metrics::NONCE_PRESIGN_CONFLICTS
                            .with_label_values(&[tx.relayer_id.as_str(), "evm"])
                            .inc();
                    }
                    // The write may have committed before its reply was lost.
                    // Use the pre-write record (no nonce hint) and let health
                    // verify occupancy before any counter change.
                    if let Err(enqueue_err) = self.schedule_relayer_nonce_health_job(&tx).await {
                        error!(
                            tx_id = %tx.id,
                            relayer_id = %tx.relayer_id,
                            error = %enqueue_err,
                            "failed to queue nonce heal for a lost presign"
                        );
                    }
                    return Err(e);
                }
                result => result?,
            }
        };

        // Apply price params for signing (recalculated on every attempt)
        let mut updated_evm_data = tx_with_nonce
            .network_data
            .get_evm_transaction_data()?
            .with_price_params(price_params.clone());
        if noop_gas_limit.is_some() {
            updated_evm_data.gas_limit = noop_gas_limit;
        }

        // Now sign the transaction - if this fails, we still have the tx with nonce saved
        let sig_result = self
            .signer
            .sign_transaction(NetworkTransactionData::Evm(updated_evm_data.clone()))
            .await?;

        let updated_evm_data =
            updated_evm_data.with_signed_transaction_data(sig_result.into_evm()?);

        let updated_tx = self
            .save_signed_payload(
                &tx_with_nonce,
                updated_evm_data,
                Some(TransactionStatus::Sent),
            )
            .await?;

        debug!(
            tx_id = %updated_tx.id,
            relayer_id = %updated_tx.relayer_id,
            status = ?updated_tx.status,
            "transaction status updated to Sent"
        );

        // after preparing the transaction, we need to submit it to the job queue
        self.job_producer
            .produce_submit_transaction_job(
                TransactionSend::submit(updated_tx.id.clone(), updated_tx.relayer_id.clone()),
                None,
            )
            .await?;

        if let Err(e) = self.send_transaction_update_notification(&updated_tx).await {
            error!(
                tx_id = %updated_tx.id,
                relayer_id = %updated_tx.relayer_id,
                status = ?TransactionStatus::Sent,
                error = %e,
                "sending transaction update notification failed after prepare"
            );
        }

        Ok(updated_tx)
    }

    /// Submits a transaction for processing.
    ///
    /// # Arguments
    ///
    /// * `tx` - The transaction model to submit.
    ///
    /// # Returns
    ///
    /// A result containing the updated transaction model or a `TransactionError`.
    async fn submit_transaction(
        &self,
        tx: TransactionRepoModel,
    ) -> Result<TransactionRepoModel, TransactionError> {
        debug!(
            tx_id = %tx.id,
            relayer_id = %tx.relayer_id,
            status = ?tx.status,
            "submitting transaction"
        );

        // If transaction is not in correct status, return Ok to avoid wasteful retries
        // (e.g., if it's already in a final state like Failed, Confirmed, etc.)
        if let Err(e) = ensure_status_one_of(
            &tx,
            &[TransactionStatus::Sent, TransactionStatus::Submitted],
            Some("submit_transaction"),
        ) {
            warn!(
                tx_id = %tx.id,
                status = ?tx.status,
                error = %e,
                "transaction not in expected status for submission, skipping"
            );
            return Ok(tx);
        }

        let evm_tx_data = tx.network_data.get_evm_transaction_data()?;

        // A tx can change while its job is queued:
        // - Converted to a NOOP: make_noop dropped the original signed bytes, and the
        //   resubmit path (cancel, status checker or chain link) signs the NOOP. An
        //   older record can still hold the original bytes; they count as unsigned.
        // - Expired before any node accepted its bytes (never sent, or released for a
        //   send that failed): the status checker replaces it with a NOOP.
        // A signed NOOP (a gap filler) never expires: its purpose is to fill the nonce.
        if is_noop(&evm_tx_data) {
            if !has_signed_payload(&evm_tx_data) {
                info!(tx_id = %tx.id, "NOOP not signed yet; resubmit delivers it");
                return Ok(tx);
            }
        } else if is_unsent(&tx)? && !is_transaction_valid(&tx.created_at, &tx.valid_until) {
            info!(tx_id = %tx.id, "transaction expired before a node accepted it; skipping submit");
            return Ok(tx);
        }

        // A duplicate job must not resend accepted bytes; that would move the
        // reprice timer and the accepted count.
        if tx.status == TransactionStatus::Submitted && !is_unsent(&tx)? {
            return Ok(tx);
        }

        if super::refresh_required(&tx) || self.defer_arbitrum_send(&tx, &evm_tx_data).await? {
            return Ok(tx);
        }
        let (tx, outcome) = self.send_stored_payload(tx).await?;
        outcome.finish(tx)
    }

    /// Handles the status of a transaction.
    ///
    /// # Arguments
    ///
    /// * `tx` - The transaction model to handle.
    ///
    /// # Returns
    ///
    /// A result containing the updated transaction model or a `TransactionError`.
    async fn handle_transaction_status(
        &self,
        tx: TransactionRepoModel,
        context: Option<StatusCheckContext>,
    ) -> Result<TransactionRepoModel, TransactionError> {
        self.handle_status_impl(tx, context).await
    }
    /// Resubmits a transaction with updated parameters.
    ///
    /// # Arguments
    ///
    /// * `tx` - The transaction model to resubmit.
    ///
    /// # Returns
    ///
    /// A result containing the resubmitted transaction model or a `TransactionError`.
    async fn resubmit_transaction(
        &self,
        tx: TransactionRepoModel,
    ) -> Result<TransactionRepoModel, TransactionError> {
        debug!(
            tx_id = %tx.id,
            relayer_id = %tx.relayer_id,
            status = ?tx.status,
            "resubmitting transaction"
        );

        // If transaction is not in correct status, return Ok to avoid wasteful retries
        if let Err(e) = ensure_status_one_of(
            &tx,
            &[TransactionStatus::Sent, TransactionStatus::Submitted],
            Some("resubmit_transaction"),
        ) {
            warn!(
                tx_id = %tx.id,
                status = ?tx.status,
                error = %e,
                "transaction not in expected status for resubmission, skipping"
            );
            return Ok(tx);
        }

        let mut evm_data = tx.network_data.get_evm_transaction_data()?;

        // A job queued before `valid_until` can run after it. Neither a resend nor a
        // repriced copy may broadcast an expired transaction; the status checker
        // replaces it with a NOOP. A NOOP never expires.
        if !is_noop(&evm_data) && !is_transaction_valid(&tx.created_at, &tx.valid_until) {
            info!(tx_id = %tx.id, "transaction expired; skipping resubmit");
            return Ok(tx);
        }

        // Duplicate jobs must not sign again before the current price expires.
        // Saved bytes that no node accepted yet are sent again instead. Bytes
        // that do not describe the record (an older NOOP conversion) are unsigned.
        let arbitrum_one = evm_data.chain_id == ARBITRUM_ONE_CHAIN_ID;
        let refresh = arbitrum_one && super::refresh_required(&tx);
        if self.defer_arbitrum_send(&tx, &evm_data).await? {
            return Ok(tx);
        }
        let signed = has_signed_payload(&evm_data);
        let resend_unsent = signed && is_unsent(&tx)?;
        if signed && !refresh && !self.should_resubmit(&tx).await? {
            return if resend_unsent {
                self.submit_transaction(tx).await
            } else {
                Ok(tx)
            };
        }

        // A NOOP never expires, so nothing else bounds its rejected reprices.
        // Past the cap it resends its saved bytes, accepted or not, since a
        // node may have dropped them. The doubled cap leaves room for the
        // payloads of the transaction it replaced.
        if signed && is_noop(&evm_data) && tx.hashes.len() > 2 * MAXIMUM_TX_PAYLOADS {
            if refresh {
                return Ok(tx);
            }
            let (tx, outcome) = self.send_stored_payload(tx).await?;
            return outcome.finish(tx);
        }

        let previous_limit = evm_data.gas_limit.unwrap_or_default();
        let mut plain_limit = None;
        let mut probed = false;
        let tx = if resend_unsent && !refresh {
            let network_model = self
                .network_repository
                .get_by_chain_id(NetworkType::Evm, evm_data.chain_id)
                .await?
                .ok_or_else(|| {
                    TransactionError::UnexpectedError(format!(
                        "Network with chain id {} not found",
                        evm_data.chain_id
                    ))
                })?;
            let network = EvmNetwork::try_from(network_model).map_err(|e| {
                TransactionError::UnexpectedError(format!(
                    "Error converting network model to EvmNetwork: {e}"
                ))
            })?;
            if is_reprice_net_due(&tx, &network)? {
                tx
            } else {
                let (released, outcome) = self.send_stored_payload(tx).await?;
                match outcome {
                    StoredSendOutcome::RefreshNoop => {
                        probed = true;
                        released
                    }
                    StoredSendOutcome::Rejected(e) => {
                        warn!(
                            tx_id = %released.id,
                            error = %e,
                            "node rejected stored bytes, repricing"
                        );
                        if network.is_arbitrum()
                            && released.noop_count.unwrap_or_default() > 0
                            && is_noop(&evm_data)
                            && super::is_intrinsic_gas_rejection(&e)
                        {
                            let estimate =
                                super::estimate_arbitrum_noop_gas(&self.provider, &evm_data)
                                    .await?;
                            if estimate.buffered <= previous_limit {
                                return Err(e.into());
                            }
                            evm_data.gas_limit = Some(estimate.buffered);
                            plain_limit = Some(estimate.plain);
                        }
                        probed = true;
                        released
                    }
                    outcome => return outcome.finish(released),
                }
            }
        } else {
            tx
        };

        let recorded_noop = is_noop(&evm_data) && tx.noop_count.unwrap_or_default() > 0;
        if arbitrum_one && recorded_noop {
            let estimate = super::estimate_arbitrum_noop_gas(&self.provider, &evm_data).await?;
            if super::refresh_required(&tx) && estimate.buffered <= previous_limit {
                return self.record_gas_rejection(&tx, &evm_data, false).await;
            }
            evm_data.gas_limit = Some(estimate.buffered);
            plain_limit = Some(estimate.plain);
        }
        clear_arbitrum_speed_quote(&mut evm_data);
        let repriced = async {
            let price = match self.checked_resubmission_price(&evm_data).await {
                Err(error @ TransactionError::InsufficientBalance(_)) if recorded_noop => {
                    let limit = match plain_limit {
                        Some(limit) => limit,
                        // Cancellation and expiry can persist an unsigned, buffered
                        // NOOP before this job runs. Never guess its plain cost.
                        None if !signed && self.is_arbitrum_network(&tx).await => {
                            super::estimate_arbitrum_noop_gas(&self.provider, &evm_data)
                                .await?
                                .plain
                        }
                        None => return Err(error),
                    };
                    // A signed candidate may already have been rejected at its
                    // previous limit. Only unsigned conversions may go lower.
                    if (signed && limit <= previous_limit)
                        || !Self::can_use_plain_limit(&evm_data, limit)
                    {
                        return Err(error);
                    }
                    evm_data.gas_limit = Some(limit);
                    self.checked_resubmission_price(&evm_data).await?
                }
                result => result?,
            };
            let Some(bumped_price_params) = price else {
                return Ok(None);
            };

            // Create new transaction data with bumped gas price
            let updated_evm_data = evm_data.with_price_params(bumped_price_params);

            // Sign the transaction
            let sig_result = self
                .signer
                .sign_transaction(NetworkTransactionData::Evm(updated_evm_data.clone()))
                .await?;

            Ok::<_, TransactionError>(Some(
                updated_evm_data.with_signed_transaction_data(sig_result.into_evm()?),
            ))
        }
        .await;

        // A reprice that is not possible must not strand saved bytes.
        // A probe in this job has just sent them.
        let final_evm_data = match repriced {
            Ok(Some(data)) => data,
            Ok(None) if resend_unsent && !probed && !arbitrum_one => {
                return self.submit_transaction(tx).await
            }
            Ok(None) => return Ok(tx),
            Err(e) if resend_unsent && !probed && !arbitrum_one => {
                warn!(
                    tx_id = %tx.id,
                    error = %e,
                    "reprice failed, sending saved bytes"
                );
                return self.submit_transaction(tx).await;
            }
            Err(e) => return Err(e),
        };

        let raw_tx = final_evm_data.raw.as_ref().ok_or_else(|| {
            TransactionError::InvalidType("Raw transaction data is missing".to_string())
        })?;

        let tx = self
            .save_signed_payload(
                &tx,
                final_evm_data.clone(),
                Some(TransactionStatus::Submitted),
            )
            .await?;

        // Send resubmitted transaction to blockchain - this is the critical operation
        let accepted = match self.provider.send_raw_transaction(raw_tx).await {
            Ok(_) => {
                // Transaction resubmitted successfully with new pricing
                true
            }
            Err(e) if super::is_arbitrum_gas_rejection(final_evm_data.chain_id, &e) => {
                return self.record_gas_rejection(&tx, &final_evm_data, false).await;
            }
            Err(e) => {
                let error_kind = Self::classify_submission_error(&e);

                match &error_kind {
                    // The prior payload can be in the mempool. Its hash is saved.
                    SubmissionErrorKind::AlreadyKnown => {
                        warn!(
                            tx_id = %tx.id,
                            error = %e,
                            error_kind = ?error_kind,
                            "resubmission indicates transaction already in mempool/mined"
                        );
                        false
                    }
                    // The node refused the new bytes; another payload holds the
                    // nonce. Record no send, so they stay unsent and a later check
                    // reprices. Receipt checks still find the other payload.
                    SubmissionErrorKind::ReplacementUnderpriced => {
                        warn!(
                            tx_id = %tx.id,
                            error = %e,
                            "node refused repriced bytes as an underpriced replacement"
                        );
                        return Ok(tx);
                    }
                    // NonceTooLow: nonce was consumed (possibly externally).
                    // Schedule nonce recovery and treat as already submitted — the
                    // status checker will determine the actual outcome.
                    SubmissionErrorKind::NonceTooLow => {
                        warn!(
                            tx_id = %tx.id,
                            error = %e,
                            "resubmission got nonce too low - scheduling nonce recovery"
                        );
                        if let Err(schedule_err) = self
                            .schedule_nonce_recovery_status_check(&tx, &error_kind)
                            .await
                        {
                            error!(
                                tx_id = %tx.id,
                                error = %schedule_err,
                                "failed to schedule nonce recovery status check during resubmission"
                            );
                        }
                        return Ok(tx);
                    }
                    // NonceTooHigh: same pattern as submit_transaction — track retries, escalate
                    SubmissionErrorKind::NonceTooHigh => {
                        self.handle_nonce_too_high(&tx, "during resubmission")
                            .await?;
                        // Return Ok — status checker handles resubmission
                        return Ok(tx);
                    }
                    // All other errors: propagate as before
                    _ => {
                        return Err(e.into());
                    }
                }
            }
        };

        let updated_tx = match self.record_send(&tx, accepted).await {
            Ok(tx) => tx,
            Err(e) if e.is_concurrent_update_conflict() => {
                // The bytes went out; the next nonce still needs its link.
                self.enqueue_next_nonce_submit(&tx).await;
                return Err(e);
            }
            Err(e) => {
                error!(
                    error = %e,
                    tx_id = %tx.id,
                    "CRITICAL: resubmitted transaction sent to blockchain but failed to update database"
                );
                // Transaction is on-chain - return original tx data to avoid wasteful retries
                tx
            }
        };

        // Chained delivery (Arbitrum only): a successful broadcast may unblock the next nonce.
        self.enqueue_next_nonce_submit(&updated_tx).await;

        Ok(updated_tx)
    }

    /// Cancels a transaction.
    ///
    /// # Arguments
    ///
    /// * `tx` - The transaction model to cancel.
    ///
    /// # Returns
    ///
    /// A result containing the transaction model or a `TransactionError`.
    async fn cancel_transaction(
        &self,
        tx: TransactionRepoModel,
    ) -> Result<TransactionRepoModel, TransactionError> {
        info!(tx_id = %tx.id, status = ?tx.status, "cancelling transaction");

        // Validate state: can only cancel transactions that are still pending
        ensure_status_one_of(
            &tx,
            &[
                TransactionStatus::Pending,
                TransactionStatus::Sent,
                TransactionStatus::Submitted,
            ],
            Some("cancel_transaction"),
        )?;

        if super::receipt_only(&tx, &tx.network_data.get_evm_transaction_data()?)
            || super::refresh_required(&tx)
        {
            return Err(TransactionError::ValidationError(
                "Reconcile the Arbitrum nonce before changing this transaction".into(),
            ));
        }
        // If the transaction is in Pending state, we can just update its status
        if tx.status == TransactionStatus::Pending {
            debug!("transaction is in pending state, updating status to canceled");
            return self
                .update_transaction_status(
                    tx,
                    TransactionStatus::Canceled,
                    Some("Transaction canceled by user".to_string()),
                )
                .await;
        }

        // Build the NOOP replacement. The transaction keeps its active status
        // (Sent/Submitted) and is marked is_canceled=true, so it is still tracked,
        // resubmitted, and recovered by the normal status machinery until the NOOP
        // actually mines — at which point it transitions to Canceled (see status.rs).
        // The is_canceled flag excludes it from active-status API views immediately.
        let update = self
            .prepare_noop_update_request(
                &tx,
                true,
                Some("Transaction canceled by user, replacing with NOOP".to_string()),
            )
            .await?;

        let updated_tx = self.cas_update(&tx, update).await?;

        // The resubmit job signs and sends the NOOP (deferred on Arbitrum while a
        // Sent NOOP is above the chain head).
        self.send_noop_resubmit_job(&updated_tx).await?;

        // Send notification for the updated transaction
        if let Err(e) = self.send_transaction_update_notification(&updated_tx).await {
            error!(
                tx_id = %updated_tx.id,
                status = ?updated_tx.status,
                "sending transaction update notification failed after cancel: {:?}",
                e
            );
        }

        debug!("original transaction updated with cancellation data");
        Ok(updated_tx)
    }

    /// Replaces a transaction with a new one.
    ///
    /// # Arguments
    ///
    /// * `old_tx` - The transaction model to replace.
    /// * `new_tx_request` - The new transaction request data.
    ///
    /// # Returns
    ///
    /// A result containing the updated transaction model or a `TransactionError`.
    async fn replace_transaction(
        &self,
        old_tx: TransactionRepoModel,
        new_tx_request: NetworkTransactionRequest,
    ) -> Result<TransactionRepoModel, TransactionError> {
        debug!("replacing transaction");

        // Validate state: can only replace transactions that are still pending
        ensure_status_one_of(
            &old_tx,
            &[
                TransactionStatus::Pending,
                TransactionStatus::Sent,
                TransactionStatus::Submitted,
            ],
            Some("replace_transaction"),
        )?;
        if super::receipt_only(&old_tx, &old_tx.network_data.get_evm_transaction_data()?)
            || super::refresh_required(&old_tx)
        {
            return Err(TransactionError::ValidationError(
                "Reconcile the Arbitrum nonce before changing this transaction".into(),
            ));
        }
        // A canceled Sent/Submitted record keeps its status until the NOOP mines.
        if old_tx.is_canceled == Some(true) {
            return Err(TransactionError::ValidationError(
                "Cannot replace a canceled transaction".to_string(),
            ));
        }

        // Extract EVM data from both old transaction and new request
        let old_evm_data = old_tx.network_data.get_evm_transaction_data()?;
        let new_evm_request = match new_tx_request {
            NetworkTransactionRequest::Evm(evm_req) => evm_req,
            _ => {
                return Err(TransactionError::InvalidType(
                    "New transaction request must be EVM type".to_string(),
                ))
            }
        };

        let network_repo_model = self
            .network_repository()
            .get_by_chain_id(NetworkType::Evm, old_evm_data.chain_id)
            .await
            .map_err(|e| {
                TransactionError::NetworkConfiguration(format!(
                    "Failed to get network by chain_id {}: {}",
                    old_evm_data.chain_id, e
                ))
            })?
            .ok_or_else(|| {
                TransactionError::NetworkConfiguration(format!(
                    "Network with chain_id {} not found",
                    old_evm_data.chain_id
                ))
            })?;

        let network = EvmNetwork::try_from(network_repo_model).map_err(|e| {
            TransactionError::NetworkConfiguration(format!("Failed to convert network model: {e}"))
        })?;

        let mut updated_evm_data =
            EvmTransactionData::for_replacement(&old_evm_data, &new_evm_request);
        // The replacement builder inherits speed and drops fees. On Arbitrum One
        // a later signing retry must never reprice an explicit replacement.
        if old_evm_data.chain_id == ARBITRUM_ONE_CHAIN_ID && new_evm_request.speed.is_none() {
            updated_evm_data.speed = None;
            updated_evm_data.gas_price = new_evm_request.gas_price;
            updated_evm_data.max_fee_per_gas = new_evm_request.max_fee_per_gas;
            updated_evm_data.max_priority_fee_per_gas = new_evm_request.max_priority_fee_per_gas;
        }

        // Nothing was broadcast for a Pending record, so there is nothing to outbid
        let skip_min_bump = network.lacks_mempool() || old_tx.status == TransactionStatus::Pending;

        // Then determine pricing strategy and calculate price parameters using the updated data
        let price_params = super::replacement::determine_replacement_pricing(
            &old_evm_data,
            &updated_evm_data,
            self.relayer(),
            &self.price_calculator,
            skip_min_bump,
        )
        .await?;

        if old_evm_data.chain_id == ARBITRUM_ONE_CHAIN_ID
            && !self.arbitrum_fee_viable(&price_params).await?
        {
            return Err(TransactionError::ValidationError(
                "Arbitrum replacement fee outside base fee and policy bounds".into(),
            ));
        }
        debug!(price_params = ?price_params, "replacement price params");

        // Apply the calculated price parameters to the updated EVM data
        let evm_data_with_price_params = updated_evm_data.with_price_params(price_params.clone());

        // Validate the relayer has sufficient balance
        self.ensure_sufficient_balance(price_params.total_cost)
            .await?;

        // Prepare signs a Pending record with its nonce. Save only the request:
        // a payload signed here would never be sent, and its hash never mined.
        let updated_tx = if old_tx.status == TransactionStatus::Pending {
            self.cas_update(
                &old_tx,
                TransactionUpdateRequest {
                    network_data: Some(NetworkTransactionData::Evm(evm_data_with_price_params)),
                    ..Default::default()
                },
            )
            .await?
        } else {
            let sig_result = self
                .signer
                .sign_transaction(NetworkTransactionData::Evm(
                    evm_data_with_price_params.clone(),
                ))
                .await?;

            let final_evm_data =
                evm_data_with_price_params.with_signed_transaction_data(sig_result.into_evm()?);

            let updated_tx = self
                .save_signed_payload(&old_tx, final_evm_data, None)
                .await?;
            self.send_transaction_submit_job(&updated_tx).await?;
            updated_tx
        };

        // Send notification
        if let Err(e) = self.send_transaction_update_notification(&updated_tx).await {
            error!(
                tx_id = %updated_tx.id,
                status = ?updated_tx.status,
                "sending transaction update notification failed after replace: {:?}",
                e
            );
        }

        Ok(updated_tx)
    }

    /// Signs a transaction.
    ///
    /// # Arguments
    ///
    /// * `tx` - The transaction model to sign.
    ///
    /// # Returns
    ///
    /// A result containing the transaction model or a `TransactionError`.
    async fn sign_transaction(
        &self,
        tx: TransactionRepoModel,
    ) -> Result<TransactionRepoModel, TransactionError> {
        Ok(tx)
    }

    /// Validates a transaction.
    ///
    /// # Arguments
    ///
    /// * `_tx` - The transaction model to validate.
    ///
    /// # Returns
    ///
    /// A result containing a boolean indicating validity or a `TransactionError`.
    async fn validate_transaction(
        &self,
        _tx: TransactionRepoModel,
    ) -> Result<bool, TransactionError> {
        Ok(true)
    }
}
// P: EvmProviderTrait,
// R: Repository<RelayerRepoModel, String>,
// T: TransactionRepository,
// J: JobProducerTrait,
// S: Signer,
// C: TransactionCounterTrait,
// PC: PriceCalculatorTrait,
// we define concrete type for the evm transaction
pub type DefaultEvmTransaction = EvmRelayerTransaction<
    EvmProvider,
    RelayerRepositoryStorage,
    NetworkRepositoryStorage,
    TransactionRepositoryStorage,
    JobProducer,
    EvmSigner,
    TransactionCounterRepositoryStorage,
    PriceCalculator<EvmGasPriceService<EvmProvider>>,
>;

/// Stored fees take precedence over speed in the calculator. Discard only
/// derived quotes on the working copy, preserving user-specified fees.
fn clear_arbitrum_speed_quote(data: &mut EvmTransactionData) {
    if data.chain_id == ARBITRUM_ONE_CHAIN_ID && data.speed.is_some() {
        data.gas_price = None;
        data.max_fee_per_gas = None;
        data.max_priority_fee_per_gas = None;
    }
}

/// A final record that was never sent but holds a nonce leaves a gap.
fn holds_unused_nonce(tx: &TransactionRepoModel) -> bool {
    matches!(
        tx.status,
        TransactionStatus::Failed | TransactionStatus::Canceled
    ) && tx.sent_at.is_none()
        && matches!(&tx.network_data, NetworkTransactionData::Evm(data) if data.nonce.is_some())
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::{
        config::{EvmNetworkConfig, NetworkConfigCommon, StatusCheckConfig},
        domain::evm::price_calculator::PriceParams,
        jobs::MockJobProducerTrait,
        models::{
            evm::Speed, EvmTransactionData, EvmTransactionRequest, NetworkConfigData, NetworkType,
            RelayerNetworkPolicy, RpcConfig, U256,
        },
        repositories::{
            InMemoryNetworkRepository, MockNetworkRepository, MockRelayerRepository,
            MockTransactionCounterTrait, MockTransactionRepository,
        },
        services::{provider::MockEvmProviderTrait, signer::MockSigner},
    };
    use chrono::Utc;
    use futures::future::ready;
    use mockall::{mock, predicate::*};

    // Create a mock for PriceCalculatorTrait
    mock! {
        pub PriceCalculator {}
        #[async_trait]
        impl PriceCalculatorTrait for PriceCalculator {
            async fn get_transaction_price_params(
                &self,
                tx_data: &EvmTransactionData,
                relayer: &RelayerRepoModel
            ) -> Result<PriceParams, TransactionError>;

            async fn calculate_bumped_gas_price(
                &self,
                tx: &EvmTransactionData,
                relayer: &RelayerRepoModel,
                force_bump: bool,
            ) -> Result<PriceParams, TransactionError>;
        }
    }

    /// Creates a NetworkRepoModel for chain_id 1; `tags` controls rollup/arbitrum gating.
    fn create_test_network_model_with_tags(tags: Vec<String>) -> NetworkRepoModel {
        let evm_config = EvmNetworkConfig {
            common: NetworkConfigCommon {
                network: "testnet".to_string(),
                from: None,
                rpc_urls: Some(vec![RpcConfig::new("https://rpc.example.com".to_string())]),
                explorer_urls: Some(vec!["https://explorer.example.com".to_string()]),
                average_blocktime_ms: Some(12000),
                is_testnet: Some(false),
                tags: Some(tags),
            },
            chain_id: Some(1),
            required_confirmations: Some(12),
            features: Some(vec!["eip1559".to_string()]),
            symbol: Some("ETH".to_string()),
            gas_price_cache: None,
            status_check: None,
        };
        NetworkRepoModel {
            id: "evm:testnet".to_string(),
            name: "testnet".to_string(),
            network_type: NetworkType::Evm,
            config: NetworkConfigData::Evm(evm_config),
        }
    }

    /// MockNetworkRepository resolving any chain id to a plain (non-rollup) network,
    /// leaving name lookups for the test to set up.
    fn chain_id_mock_network() -> MockNetworkRepository {
        let mut mock_network = MockNetworkRepository::new();
        mock_network
            .expect_get_by_chain_id()
            .returning(|_, _| Ok(Some(create_test_network_model_with_tags(vec![]))));
        mock_network
    }

    /// MockNetworkRepository resolving any chain id or name to a plain (non-rollup) network.
    fn default_mock_network() -> MockNetworkRepository {
        let mut mock_network = chain_id_mock_network();
        mock_network
            .expect_get_by_name()
            .returning(|_, _| Ok(Some(create_test_network_model_with_tags(vec![]))));
        mock_network
    }

    /// MockNetworkRepository resolving the relayer's network name to an Arbitrum-based
    /// rollup network. The chain-id lookup returns a plain network, so a test using
    /// this mock fails if Arbitrum detection resolves by chain id.
    fn arbitrum_mock_network() -> MockNetworkRepository {
        let mut mock_network = MockNetworkRepository::new();
        mock_network
            .expect_get_by_chain_id()
            .returning(|_, _| Ok(Some(create_test_network_model_with_tags(vec![]))));
        mock_network
            .expect_get_by_name()
            .with(eq(NetworkType::Evm), eq("mainnet"))
            .returning(|_, _| {
                Ok(Some(create_test_network_model_with_tags(vec![
                    "rollup".to_string(),
                    "arbitrum-based".to_string(),
                ])))
            });
        mock_network
    }

    fn expect_lifecycle_updates(
        repo: &mut MockTransactionRepository,
        initial: &TransactionRepoModel,
        count: usize,
    ) {
        let mut current = initial.clone();
        repo.expect_partial_update_if_version()
            .times(count)
            .returning(move |_, version, update| {
                assert_eq!(version, current.version);
                current.version += 1;
                current.apply_partial_update(update);
                Ok(current.clone())
            });
    }

    fn expect_release_write(repo: &mut MockTransactionRepository, initial: &TransactionRepoModel) {
        let mut released = initial.clone();
        repo.expect_partial_update_if_version()
            .times(1)
            .withf(|_, _, update| {
                update.status == Some(TransactionStatus::Submitted)
                    && update.sent_at.is_none()
                    && update.metadata.is_none()
            })
            .returning(move |_, _, update| {
                released.version += 1;
                released.apply_partial_update(update);
                Ok(released.clone())
            });
    }

    // Helper to create a relayer model with specific configuration for these tests
    fn create_test_relayer() -> RelayerRepoModel {
        create_test_relayer_with_policy(crate::models::RelayerEvmPolicy {
            include_revert_data: None,
            min_balance: Some(100000000000000000u128), // 0.1 ETH
            gas_limit_estimation: Some(true),
            gas_price_cap: Some(100000000000), // 100 Gwei
            whitelist_receivers: Some(vec!["0xRecipient".to_string()]),
            eip1559_pricing: Some(false),
            private_transactions: Some(false),
        })
    }

    fn create_test_relayer_with_policy(evm_policy: RelayerEvmPolicy) -> RelayerRepoModel {
        RelayerRepoModel {
            id: "test-relayer-id".to_string(),
            name: "Test Relayer".to_string(),
            network: "mainnet".to_string(),
            address: "0xSender".to_string(),
            paused: false,
            system_disabled: false,
            signer_id: "test-signer-id".to_string(),
            notification_id: Some("test-notification-id".to_string()),
            policies: RelayerNetworkPolicy::Evm(evm_policy),
            network_type: NetworkType::Evm,
            custom_rpc_urls: None,
            ..Default::default()
        }
    }

    // Helper to create test transaction with specific configuration for these tests
    fn create_test_transaction() -> TransactionRepoModel {
        TransactionRepoModel {
            version: 0,
            id: "test-tx-id".to_string(),
            relayer_id: "test-relayer-id".to_string(),
            status: TransactionStatus::Pending,
            status_reason: None,
            created_at: Utc::now().to_rfc3339(),
            sent_at: None,
            confirmed_at: None,
            valid_until: None,
            delete_at: None,
            network_type: NetworkType::Evm,
            network_data: NetworkTransactionData::Evm(EvmTransactionData {
                chain_id: 1,
                from: "0xSender".to_string(),
                to: Some("0xRecipient".to_string()),
                value: U256::from(1000000000000000000u64), // 1 ETH
                data: Some("0xData".to_string()),
                gas_limit: Some(21000),
                gas_price: Some(20000000000), // 20 Gwei
                max_fee_per_gas: None,
                max_priority_fee_per_gas: None,
                nonce: None,
                signature: None,
                hash: None,
                speed: Some(Speed::Fast),
                raw: None,
            }),
            priced_at: None,
            hashes: Vec::new(),
            noop_count: None,
            is_canceled: Some(false),
            metadata: None,
        }
    }

    fn create_test_network_repo_model(
        network: &str,
        retry_delay_seconds: Option<u64>,
    ) -> NetworkRepoModel {
        NetworkRepoModel::new_evm(EvmNetworkConfig {
            common: NetworkConfigCommon {
                network: network.to_string(),
                from: None,
                rpc_urls: Some(vec![RpcConfig::new("https://rpc.example.com".to_string())]),
                explorer_urls: None,
                average_blocktime_ms: Some(12_000),
                is_testnet: Some(false),
                tags: None,
            },
            chain_id: Some(1),
            required_confirmations: Some(1),
            status_check: Some(StatusCheckConfig {
                initial_delay_seconds: None,
                retry_delay_seconds,
            }),
            features: Some(vec!["eip1559".to_string()]),
            symbol: Some("ETH".to_string()),
            gas_price_cache: None,
        })
    }

    #[tokio::test]
    async fn test_nonce_recovery_still_schedules_when_retry_delay_lookup_fails() {
        let mut mock_network = MockNetworkRepository::new();
        mock_network
            .expect_get_by_name()
            .with(eq(NetworkType::Evm), eq("mainnet"))
            .times(1)
            .return_once(|_, _| {
                Err(crate::models::RepositoryError::ConnectionError(
                    "network repository unavailable".to_string(),
                ))
            });

        let mut mock_job_producer = MockJobProducerTrait::new();
        mock_job_producer
            .expect_produce_check_transaction_status_job()
            .times(1)
            .withf(|job, _| {
                job.status_check_retry_delay_seconds == DEFAULT_EVM_STATUS_CHECK_RETRY_DELAY_SECONDS
                    && job
                        .metadata
                        .as_ref()
                        .is_some_and(|metadata| metadata.contains_key(TX_NONCE_RECONCILE_TRIGGER))
            })
            .returning(|_, _| Box::pin(ready(Ok(()))));

        let evm_transaction = EvmRelayerTransaction {
            relayer: create_test_relayer(),
            provider: MockEvmProviderTrait::new(),
            relayer_repository: Arc::new(MockRelayerRepository::new()),
            network_repository: Arc::new(mock_network),
            transaction_repository: Arc::new(MockTransactionRepository::new()),
            transaction_counter_service: Arc::new(MockTransactionCounterTrait::new()),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: MockPriceCalculator::new(),
            signer: MockSigner::new(),
        };

        let result = evm_transaction
            .schedule_nonce_recovery_status_check(
                &create_test_transaction(),
                &SubmissionErrorKind::NonceTooLow,
            )
            .await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_status_retry_delay_uses_relayer_network_when_chain_ids_match() {
        let fast = create_test_network_repo_model("fast", Some(5));
        let slow = create_test_network_repo_model("slow", Some(100));

        let network_repository = Arc::new(InMemoryNetworkRepository::new());
        network_repository.create(fast).await.unwrap();
        network_repository.create(slow).await.unwrap();

        for (network, expected_delay) in [("fast", 5), ("slow", 100)] {
            let mut relayer = create_test_relayer();
            relayer.network = network.to_string();
            let mut job_producer = MockJobProducerTrait::new();
            job_producer
                .expect_produce_check_transaction_status_job()
                .times(1)
                .withf(move |job, _| job.status_check_retry_delay_seconds == expected_delay)
                .returning(|_, _| Box::pin(ready(Ok(()))));

            let evm_transaction = EvmRelayerTransaction {
                relayer,
                provider: MockEvmProviderTrait::new(),
                relayer_repository: Arc::new(MockRelayerRepository::new()),
                network_repository: network_repository.clone(),
                transaction_repository: Arc::new(MockTransactionRepository::new()),
                transaction_counter_service: Arc::new(MockTransactionCounterTrait::new()),
                job_producer: Arc::new(job_producer),
                price_calculator: MockPriceCalculator::new(),
                signer: MockSigner::new(),
            };

            evm_transaction
                .schedule_status_check(&create_test_transaction(), None, None)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn test_prepare_transaction_with_sufficient_balance() {
        let mut mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mut mock_signer = MockSigner::new();
        let mut mock_job_producer = MockJobProducerTrait::new();
        let mut mock_price_calculator = MockPriceCalculator::new();
        let mut counter_service = MockTransactionCounterTrait::new();

        let relayer = create_test_relayer();
        let test_tx = create_test_transaction();

        counter_service
            .expect_get_and_increment()
            .returning(|_, _| Box::pin(ready(Ok(42))));

        let price_params = PriceParams {
            gas_price: Some(30000000000),
            max_fee_per_gas: None,
            max_priority_fee_per_gas: None,
            is_min_bumped: None,
            extra_fee: None,
            total_cost: U256::from(630000000000000u64),
        };
        mock_price_calculator
            .expect_get_transaction_price_params()
            .returning(move |_, _| Ok(price_params.clone()));

        mock_signer.expect_sign_transaction().returning(|_| {
            Box::pin(ready(Ok(
                crate::domain::relayer::SignTransactionResponse::Evm(
                    crate::domain::relayer::SignTransactionResponseEvm {
                        hash: "0xtx_hash".to_string(),
                        signature: crate::models::EvmTransactionDataSignature {
                            r: "r".to_string(),
                            s: "s".to_string(),
                            v: 1,
                            sig: "0xsignature".to_string(),
                        },
                        raw: vec![1, 2, 3],
                    },
                ),
            )))
        });

        mock_provider
            .expect_get_balance()
            .with(eq("0xSender"))
            .returning(|_| Box::pin(ready(Ok(U256::from(1000000000000000000u64)))));

        // Mock get_block_by_number for gas limit validation (tx has gas_limit: Some(21000))
        mock_provider
            .expect_get_block_by_number()
            .times(1)
            .returning(|| {
                Box::pin(async {
                    use alloy::{network::AnyRpcBlock, rpc::types::Block};
                    let mut block: Block = Block::default();
                    // Set block gas limit to 30M (higher than tx gas limit of 21_000)
                    block.header.gas_limit = 30_000_000u64;
                    Ok(AnyRpcBlock::from(block))
                })
            });

        let fresh_tx = test_tx.clone();
        mock_transaction
            .expect_get_by_id_on_primary()
            .returning(move |_| Ok(fresh_tx.clone()));
        let test_tx_clone = test_tx.clone();
        mock_transaction
            .expect_partial_update_if_version()
            .returning(move |_, _, update| {
                let mut updated_tx = test_tx_clone.clone();
                if let Some(status) = &update.status {
                    updated_tx.status = status.clone();
                }
                if let Some(network_data) = &update.network_data {
                    updated_tx.network_data = network_data.clone();
                }
                if let Some(hashes) = &update.hashes {
                    updated_tx.hashes = hashes.clone();
                }
                Ok(updated_tx)
            });

        mock_job_producer
            .expect_produce_submit_transaction_job()
            .returning(|_, _| Box::pin(ready(Ok(()))));
        mock_job_producer
            .expect_produce_send_notification_job()
            .returning(|_, _| Box::pin(ready(Ok(()))));

        let mock_network = default_mock_network();

        let evm_transaction = EvmRelayerTransaction {
            relayer: relayer.clone(),
            provider: mock_provider,
            relayer_repository: Arc::new(mock_relayer),
            network_repository: Arc::new(mock_network),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(counter_service),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: mock_price_calculator,
            signer: mock_signer,
        };

        let result = evm_transaction.prepare_transaction(test_tx.clone()).await;
        assert!(result.is_ok());
        let prepared_tx = result.unwrap();
        assert_eq!(prepared_tx.status, TransactionStatus::Sent);
        assert!(!prepared_tx.hashes.is_empty());
    }

    #[tokio::test]
    async fn test_prepare_transaction_with_insufficient_balance() {
        let mut mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mut mock_signer = MockSigner::new();
        let mut mock_job_producer = MockJobProducerTrait::new();
        let mut mock_price_calculator = MockPriceCalculator::new();
        let mut counter_service = MockTransactionCounterTrait::new();

        let relayer = create_test_relayer_with_policy(RelayerEvmPolicy {
            gas_limit_estimation: Some(false),
            min_balance: Some(100000000000000000u128),
            ..Default::default()
        });
        let test_tx = create_test_transaction();

        counter_service
            .expect_get_and_increment()
            .returning(|_, _| Box::pin(ready(Ok(42))));

        let price_params = PriceParams {
            gas_price: Some(30000000000),
            max_fee_per_gas: None,
            max_priority_fee_per_gas: None,
            is_min_bumped: None,
            extra_fee: None,
            total_cost: U256::from(630000000000000u64),
        };
        mock_price_calculator
            .expect_get_transaction_price_params()
            .returning(move |_, _| Ok(price_params.clone()));

        mock_signer.expect_sign_transaction().returning(|_| {
            Box::pin(ready(Ok(
                crate::domain::relayer::SignTransactionResponse::Evm(
                    crate::domain::relayer::SignTransactionResponseEvm {
                        hash: "0xtx_hash".to_string(),
                        signature: crate::models::EvmTransactionDataSignature {
                            r: "r".to_string(),
                            s: "s".to_string(),
                            v: 1,
                            sig: "0xsignature".to_string(),
                        },
                        raw: vec![1, 2, 3],
                    },
                ),
            )))
        });

        mock_provider
            .expect_get_balance()
            .with(eq("0xSender"))
            .returning(|_| Box::pin(ready(Ok(U256::from(90000000000000000u64)))));

        // Mock get_block_by_number for gas limit validation (tx has gas_limit: Some(21000))
        mock_provider
            .expect_get_block_by_number()
            .times(1)
            .returning(|| {
                Box::pin(async {
                    use alloy::{network::AnyRpcBlock, rpc::types::Block};
                    let mut block: Block = Block::default();
                    // Set block gas limit to 30M (higher than tx gas limit of 21_000)
                    block.header.gas_limit = 30_000_000u64;
                    Ok(AnyRpcBlock::from(block))
                })
            });

        let fresh_tx = test_tx.clone();
        mock_transaction
            .expect_get_by_id_on_primary()
            .returning(move |_| Ok(fresh_tx.clone()));
        let test_tx_clone = test_tx.clone();
        mock_transaction
            .expect_partial_update_if_version()
            .withf(move |id, _, update| {
                id == "test-tx-id" && update.status == Some(TransactionStatus::Failed)
            })
            .returning(move |_, _, update| {
                let mut updated_tx = test_tx_clone.clone();
                updated_tx.status = update.status.unwrap_or(updated_tx.status);
                updated_tx.status_reason = update.status_reason.clone();
                Ok(updated_tx)
            });

        mock_job_producer
            .expect_produce_send_notification_job()
            .returning(|_, _| Box::pin(ready(Ok(()))));

        let mock_network = default_mock_network();

        let evm_transaction = EvmRelayerTransaction {
            relayer: relayer.clone(),
            provider: mock_provider,
            relayer_repository: Arc::new(mock_relayer),
            network_repository: Arc::new(mock_network),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(counter_service),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: mock_price_calculator,
            signer: mock_signer,
        };

        let result = evm_transaction.prepare_transaction(test_tx.clone()).await;
        assert!(result.is_ok(), "Expected Ok, got: {result:?}");

        let updated_tx = result.unwrap();
        assert_eq!(
            updated_tx.status,
            TransactionStatus::Failed,
            "Transaction should be marked as Failed"
        );
        assert!(
            updated_tx.status_reason.is_some(),
            "Status reason should be set"
        );
        assert!(
            updated_tx
                .status_reason
                .as_ref()
                .unwrap()
                .to_lowercase()
                .contains("insufficient balance"),
            "Status reason should contain insufficient balance error, got: {:?}",
            updated_tx.status_reason
        );
    }

    /// Prepares an Arbitrum self-transfer whose gas limit is the buffered estimate
    /// (38_500 for an estimate of 35_000), at 1 gwei. Returns the prepared transaction
    /// and the gas limit it was signed with.
    async fn prepare_arbitrum_self_transfer(
        balance_gwei: u64,
        noop_count: Option<u32>,
    ) -> (TransactionRepoModel, Option<u64>) {
        let mut mock_transaction = MockTransactionRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mut mock_signer = MockSigner::new();
        let mut mock_job_producer = MockJobProducerTrait::new();
        let mut mock_price_calculator = MockPriceCalculator::new();

        let relayer = create_test_relayer_with_policy(RelayerEvmPolicy {
            min_balance: Some(0),
            ..Default::default()
        });
        let mut test_tx = create_test_transaction();
        test_tx.noop_count = noop_count;
        let mut evm_data = test_tx.network_data.get_evm_transaction_data().unwrap();
        evm_data.value = U256::ZERO;
        evm_data.data = Some("0x".to_string());
        evm_data.to = Some(evm_data.from.clone());
        evm_data.speed = Some(Speed::Fast);
        evm_data.gas_price = None;
        evm_data.gas_limit = Some(38_500);
        evm_data.nonce = Some(7);
        test_tx.network_data = NetworkTransactionData::Evm(evm_data);

        mock_price_calculator
            .expect_get_transaction_price_params()
            .returning(|data, _| {
                Ok(PriceParams {
                    gas_price: Some(1_000_000_000),
                    max_fee_per_gas: None,
                    max_priority_fee_per_gas: None,
                    is_min_bumped: None,
                    extra_fee: None,
                    total_cost: U256::from(data.gas_limit.unwrap()) * U256::from(1_000_000_000u64),
                })
            });

        mock_provider.expect_get_balance().returning(move |_| {
            Box::pin(ready(Ok(
                U256::from(balance_gwei) * U256::from(1_000_000_000u64)
            )))
        });
        mock_provider
            .expect_estimate_gas()
            .returning(|_| Box::pin(ready(Ok(35_000))));
        mock_provider.expect_get_block_by_number().returning(|| {
            Box::pin(async {
                use alloy::{network::AnyRpcBlock, rpc::types::Block};
                let mut block: Block = Block::default();
                block.header.gas_limit = 30_000_000u64;
                Ok(AnyRpcBlock::from(block))
            })
        });

        let signed_gas_limit = Arc::new(std::sync::Mutex::new(None));
        let signed_gas_limit_clone = signed_gas_limit.clone();
        mock_signer
            .expect_sign_transaction()
            .returning(move |data| {
                *signed_gas_limit_clone.lock().unwrap() =
                    data.get_evm_transaction_data().unwrap().gas_limit;
                Box::pin(ready(Ok(
                    crate::domain::relayer::SignTransactionResponse::Evm(
                        crate::domain::relayer::SignTransactionResponseEvm {
                            hash: "0xtx_hash".to_string(),
                            signature: crate::models::EvmTransactionDataSignature {
                                r: "r".to_string(),
                                s: "s".to_string(),
                                v: 1,
                                sig: "0xsignature".to_string(),
                            },
                            raw: vec![1, 2, 3],
                        },
                    ),
                )))
            });

        let fresh_tx = test_tx.clone();
        mock_transaction
            .expect_get_by_id_on_primary()
            .returning(move |_| Ok(fresh_tx.clone()));
        let test_tx_clone = test_tx.clone();
        mock_transaction
            .expect_partial_update_if_version()
            .returning(move |_, _, update| {
                let mut updated_tx = test_tx_clone.clone();
                updated_tx.apply_partial_update(update);
                Ok(updated_tx)
            });

        mock_job_producer
            .expect_produce_submit_transaction_job()
            .returning(|_, _| Box::pin(ready(Ok(()))));
        mock_job_producer
            .expect_produce_send_notification_job()
            .returning(|_, _| Box::pin(ready(Ok(()))));
        // A failed NOOP releases its nonce, which queues a nonce health check
        mock_job_producer
            .expect_produce_relayer_health_check_job()
            .returning(|_, _| Box::pin(ready(Ok(()))));

        let evm_transaction = EvmRelayerTransaction {
            relayer,
            provider: mock_provider,
            relayer_repository: Arc::new(MockRelayerRepository::new()),
            network_repository: Arc::new(arbitrum_mock_network()),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(MockTransactionCounterTrait::new()),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: mock_price_calculator,
            signer: mock_signer,
        };

        let prepared = evm_transaction.prepare_transaction(test_tx).await.unwrap();
        let signed = *signed_gas_limit.lock().unwrap();
        (prepared, signed)
    }

    #[tokio::test]
    async fn test_prepare_arbitrum_noop_keeps_affordable_buffer() {
        let (tx, signed_gas_limit) = prepare_arbitrum_self_transfer(38_500, Some(1)).await;
        assert_eq!(tx.status, TransactionStatus::Sent);
        assert_eq!(signed_gas_limit, Some(38_500));
    }

    #[tokio::test]
    async fn test_prepare_arbitrum_noop_falls_back_to_estimate_when_buffer_unaffordable() {
        let (tx, signed_gas_limit) = prepare_arbitrum_self_transfer(36_000, Some(1)).await;
        assert_eq!(tx.status, TransactionStatus::Sent);
        assert_eq!(signed_gas_limit, Some(35_000));
    }

    #[tokio::test]
    async fn test_prepare_arbitrum_self_transfer_preserves_explicit_gas_limit() {
        // The balance covers 35,000 gas, but the caller requested 38,500.
        for count in [None, Some(0)] {
            let (tx, signed) = prepare_arbitrum_self_transfer(36_000, count).await;
            assert_eq!(tx.status, TransactionStatus::Failed);
            assert_eq!(signed, None);
            assert_eq!(
                tx.network_data
                    .get_evm_transaction_data()
                    .unwrap()
                    .gas_limit,
                Some(38_500)
            );
        }
    }

    #[tokio::test]
    async fn test_prepare_arbitrum_noop_fails_when_estimate_unaffordable() {
        let (tx, signed_gas_limit) = prepare_arbitrum_self_transfer(30_000, Some(1)).await;
        assert_eq!(tx.status, TransactionStatus::Failed);
        assert_eq!(signed_gas_limit, None);
    }

    #[tokio::test]
    async fn test_prepare_transaction_with_gas_limit_exceeding_block_limit() {
        let mut mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mock_signer = MockSigner::new();
        let mut mock_job_producer = MockJobProducerTrait::new();
        let mock_price_calculator = MockPriceCalculator::new();
        let mut counter_service = MockTransactionCounterTrait::new();

        let relayer = create_test_relayer_with_policy(RelayerEvmPolicy {
            gas_limit_estimation: Some(false), // User provides gas limit
            min_balance: Some(100000000000000000u128),
            ..Default::default()
        });

        // Create a transaction with a gas limit that exceeds block gas limit
        let mut test_tx = create_test_transaction();
        if let NetworkTransactionData::Evm(ref mut evm_data) = test_tx.network_data {
            evm_data.gas_limit = Some(30_000_001); // Exceeds typical block gas limit of 30M
        }

        counter_service
            .expect_get_and_increment()
            .returning(|_, _| Box::pin(ready(Ok(42))));

        // Mock get_block_by_number to return a block with gas_limit lower than tx gas_limit
        mock_provider
            .expect_get_block_by_number()
            .times(1)
            .returning(|| {
                Box::pin(async {
                    use alloy::{network::AnyRpcBlock, rpc::types::Block};
                    let mut block: Block = Block::default();
                    // Set block gas limit to 30M (lower than tx gas limit of 30_000_001)
                    block.header.gas_limit = 30_000_000u64;
                    Ok(AnyRpcBlock::from(block))
                })
            });

        // Mock partial_update to be called when marking transaction as failed
        let fresh_tx = test_tx.clone();
        mock_transaction
            .expect_get_by_id_on_primary()
            .returning(move |_| Ok(fresh_tx.clone()));
        let test_tx_clone = test_tx.clone();
        mock_transaction
            .expect_partial_update_if_version()
            .withf(move |id, _, update| {
                id == "test-tx-id"
                    && update.status == Some(TransactionStatus::Failed)
                    && update.status_reason.is_some()
                    && update
                        .status_reason
                        .as_ref()
                        .unwrap()
                        .contains("exceeds block gas limit")
            })
            .returning(move |_, _, update| {
                let mut updated_tx = test_tx_clone.clone();
                updated_tx.status = update.status.unwrap_or(updated_tx.status);
                updated_tx.status_reason = update.status_reason.clone();
                Ok(updated_tx)
            });

        mock_job_producer
            .expect_produce_send_notification_job()
            .returning(|_, _| Box::pin(ready(Ok(()))));

        let mock_network = default_mock_network();

        let evm_transaction = EvmRelayerTransaction {
            relayer: relayer.clone(),
            provider: mock_provider,
            relayer_repository: Arc::new(mock_relayer),
            network_repository: Arc::new(mock_network),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(counter_service),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: mock_price_calculator,
            signer: mock_signer,
        };

        let result = evm_transaction.prepare_transaction(test_tx.clone()).await;
        assert!(result.is_ok(), "Expected Ok, got: {result:?}");

        let updated_tx = result.unwrap();
        assert_eq!(
            updated_tx.status,
            TransactionStatus::Failed,
            "Transaction should be marked as Failed"
        );
        assert!(
            updated_tx.status_reason.is_some(),
            "Status reason should be set"
        );
        assert!(
            updated_tx
                .status_reason
                .as_ref()
                .unwrap()
                .contains("exceeds block gas limit"),
            "Status reason should mention gas limit exceeds block gas limit, got: {:?}",
            updated_tx.status_reason
        );
        assert!(
            updated_tx
                .status_reason
                .as_ref()
                .unwrap()
                .contains("30000001"),
            "Status reason should contain transaction gas limit, got: {:?}",
            updated_tx.status_reason
        );
        assert!(
            updated_tx
                .status_reason
                .as_ref()
                .unwrap()
                .contains("30000000"),
            "Status reason should contain block gas limit, got: {:?}",
            updated_tx.status_reason
        );
    }

    #[tokio::test]
    async fn test_prepare_transaction_with_gas_limit_within_block_limit() {
        let mut mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mut mock_signer = MockSigner::new();
        let mut mock_job_producer = MockJobProducerTrait::new();
        let mut mock_price_calculator = MockPriceCalculator::new();
        let mut counter_service = MockTransactionCounterTrait::new();

        let relayer = create_test_relayer_with_policy(RelayerEvmPolicy {
            gas_limit_estimation: Some(false), // User provides gas limit
            min_balance: Some(100000000000000000u128),
            ..Default::default()
        });

        // Create a transaction with a gas limit within block gas limit
        let mut test_tx = create_test_transaction();
        if let NetworkTransactionData::Evm(ref mut evm_data) = test_tx.network_data {
            evm_data.gas_limit = Some(21_000); // Within typical block gas limit of 30M
        }

        counter_service
            .expect_get_and_increment()
            .returning(|_, _| Box::pin(ready(Ok(42))));

        let price_params = PriceParams {
            gas_price: Some(30000000000),
            max_fee_per_gas: None,
            max_priority_fee_per_gas: None,
            is_min_bumped: None,
            extra_fee: None,
            total_cost: U256::from(630000000000000u64),
        };
        mock_price_calculator
            .expect_get_transaction_price_params()
            .returning(move |_, _| Ok(price_params.clone()));

        mock_signer.expect_sign_transaction().returning(|_| {
            Box::pin(ready(Ok(
                crate::domain::relayer::SignTransactionResponse::Evm(
                    crate::domain::relayer::SignTransactionResponseEvm {
                        hash: "0xtx_hash".to_string(),
                        signature: crate::models::EvmTransactionDataSignature {
                            r: "r".to_string(),
                            s: "s".to_string(),
                            v: 1,
                            sig: "0xsignature".to_string(),
                        },
                        raw: vec![1, 2, 3],
                    },
                ),
            )))
        });

        mock_provider
            .expect_get_balance()
            .with(eq("0xSender"))
            .returning(|_| Box::pin(ready(Ok(U256::from(1000000000000000000u64)))));

        // Mock get_block_by_number to return a block with gas_limit higher than tx gas_limit
        mock_provider
            .expect_get_block_by_number()
            .times(1)
            .returning(|| {
                Box::pin(async {
                    use alloy::{network::AnyRpcBlock, rpc::types::Block};
                    let mut block: Block = Block::default();
                    // Set block gas limit to 30M (higher than tx gas limit of 21_000)
                    block.header.gas_limit = 30_000_000u64;
                    Ok(AnyRpcBlock::from(block))
                })
            });

        let fresh_tx = test_tx.clone();
        mock_transaction
            .expect_get_by_id_on_primary()
            .returning(move |_| Ok(fresh_tx.clone()));
        let test_tx_clone = test_tx.clone();
        mock_transaction
            .expect_partial_update_if_version()
            .returning(move |_, _, update| {
                let mut updated_tx = test_tx_clone.clone();
                if let Some(status) = &update.status {
                    updated_tx.status = status.clone();
                }
                if let Some(network_data) = &update.network_data {
                    updated_tx.network_data = network_data.clone();
                }
                if let Some(hashes) = &update.hashes {
                    updated_tx.hashes = hashes.clone();
                }
                Ok(updated_tx)
            });

        mock_job_producer
            .expect_produce_submit_transaction_job()
            .returning(|_, _| Box::pin(ready(Ok(()))));
        mock_job_producer
            .expect_produce_send_notification_job()
            .returning(|_, _| Box::pin(ready(Ok(()))));

        let mock_network = default_mock_network();

        let evm_transaction = EvmRelayerTransaction {
            relayer: relayer.clone(),
            provider: mock_provider,
            relayer_repository: Arc::new(mock_relayer),
            network_repository: Arc::new(mock_network),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(counter_service),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: mock_price_calculator,
            signer: mock_signer,
        };

        let result = evm_transaction.prepare_transaction(test_tx.clone()).await;
        assert!(result.is_ok(), "Expected Ok, got: {result:?}");

        let prepared_tx = result.unwrap();
        // Transaction should proceed normally (not be marked as Failed)
        assert_eq!(prepared_tx.status, TransactionStatus::Sent);
        assert!(!prepared_tx.hashes.is_empty());
    }

    #[tokio::test]
    async fn test_cancel_transaction() {
        // Test Case 1: Canceling a pending transaction
        {
            // Create mocks for all dependencies
            let mut mock_transaction = MockTransactionRepository::new();
            let mock_relayer = MockRelayerRepository::new();
            let mock_provider = MockEvmProviderTrait::new();
            let mock_signer = MockSigner::new();
            let mut mock_job_producer = MockJobProducerTrait::new();
            let mock_price_calculator = MockPriceCalculator::new();
            let counter_service = MockTransactionCounterTrait::new();

            // Create test relayer and pending transaction
            let relayer = create_test_relayer();
            let mut test_tx = create_test_transaction();
            test_tx.status = TransactionStatus::Pending;

            // Transaction repository should update the transaction with Canceled status
            let test_tx_clone = test_tx.clone();
            mock_transaction
                .expect_partial_update_if_version()
                .withf(move |id, _, update| {
                    id == "test-tx-id" && update.status == Some(TransactionStatus::Canceled)
                })
                .returning(move |_, _, update| {
                    let mut updated_tx = test_tx_clone.clone();
                    updated_tx.status = update.status.unwrap_or(updated_tx.status);
                    Ok(updated_tx)
                });

            // Job producer should send notification
            mock_job_producer
                .expect_produce_send_notification_job()
                .returning(|_, _| Box::pin(ready(Ok(()))));

            let mock_network = default_mock_network();

            // Set up EVM transaction with the mocks
            let evm_transaction = EvmRelayerTransaction {
                relayer: relayer.clone(),
                provider: mock_provider,
                relayer_repository: Arc::new(mock_relayer),
                network_repository: Arc::new(mock_network),
                transaction_repository: Arc::new(mock_transaction),
                transaction_counter_service: Arc::new(counter_service),
                job_producer: Arc::new(mock_job_producer),
                price_calculator: mock_price_calculator,
                signer: mock_signer,
            };

            // Call cancel_transaction and verify it succeeds
            let result = evm_transaction.cancel_transaction(test_tx.clone()).await;
            assert!(result.is_ok());
            let cancelled_tx = result.unwrap();
            assert_eq!(cancelled_tx.id, "test-tx-id");
            assert_eq!(cancelled_tx.status, TransactionStatus::Canceled);
        }

        // Test Case 2: Canceling a submitted transaction
        {
            // Create mocks for all dependencies
            let mut mock_transaction = MockTransactionRepository::new();
            let mock_relayer = MockRelayerRepository::new();
            let mock_provider = MockEvmProviderTrait::new();
            let mut mock_signer = MockSigner::new();
            let mut mock_job_producer = MockJobProducerTrait::new();
            let mut mock_price_calculator = MockPriceCalculator::new();
            let counter_service = MockTransactionCounterTrait::new();

            // Create test relayer and submitted transaction
            let relayer = create_test_relayer();
            let mut test_tx = create_test_transaction();
            test_tx.status = TransactionStatus::Submitted;
            test_tx.sent_at = Some(Utc::now().to_rfc3339());
            test_tx.network_data = NetworkTransactionData::Evm(EvmTransactionData {
                nonce: Some(42),
                hash: Some("0xoriginal_hash".to_string()),
                ..test_tx.network_data.get_evm_transaction_data().unwrap()
            });

            // Set up price calculator expectations for cancellation tx
            mock_price_calculator
                .expect_get_transaction_price_params()
                .return_once(move |_, _| {
                    Ok(PriceParams {
                        gas_price: Some(40000000000), // 40 Gwei (higher than original)
                        max_fee_per_gas: None,
                        max_priority_fee_per_gas: None,
                        is_min_bumped: Some(true),
                        extra_fee: Some(U256::ZERO),
                        total_cost: U256::ZERO,
                    })
                });

            // Signer should be called to sign the cancellation transaction
            mock_signer.expect_sign_transaction().returning(|_| {
                Box::pin(ready(Ok(
                    crate::domain::relayer::SignTransactionResponse::Evm(
                        crate::domain::relayer::SignTransactionResponseEvm {
                            hash: "0xcancellation_hash".to_string(),
                            signature: crate::models::EvmTransactionDataSignature {
                                r: "r".to_string(),
                                s: "s".to_string(),
                                v: 1,
                                sig: "0xsignature".to_string(),
                            },
                            raw: vec![1, 2, 3],
                        },
                    ),
                )))
            });

            // Transaction repository should update the transaction
            let test_tx_clone = test_tx.clone();
            mock_transaction
                .expect_partial_update_if_version()
                .returning(move |tx_id, _, update| {
                    let mut updated_tx = test_tx_clone.clone();
                    updated_tx.id = tx_id;
                    updated_tx.status = update.status.unwrap_or(updated_tx.status);
                    updated_tx.network_data =
                        update.network_data.unwrap_or(updated_tx.network_data);
                    updated_tx.is_canceled = update.is_canceled.or(updated_tx.is_canceled);
                    if let Some(hashes) = update.hashes {
                        updated_tx.hashes = hashes;
                    }
                    Ok(updated_tx)
                });

            // Job producer expectations
            mock_job_producer
                .expect_produce_submit_transaction_job()
                .returning(|_, _| Box::pin(ready(Ok(()))));
            mock_job_producer
                .expect_produce_send_notification_job()
                .returning(|_, _| Box::pin(ready(Ok(()))));

            // Network repository expectations for cancellation NOOP transaction
            let mut mock_network = MockNetworkRepository::new();
            mock_network
                .expect_get_by_chain_id()
                .with(eq(NetworkType::Evm), eq(1))
                .returning(|_, _| {
                    use crate::config::{EvmNetworkConfig, NetworkConfigCommon};
                    use crate::models::{NetworkConfigData, NetworkRepoModel, RpcConfig};

                    let config = EvmNetworkConfig {
                        common: NetworkConfigCommon {
                            network: "mainnet".to_string(),
                            from: None,
                            rpc_urls: Some(vec![RpcConfig::new(
                                "https://rpc.example.com".to_string(),
                            )]),
                            explorer_urls: None,
                            average_blocktime_ms: Some(12000),
                            is_testnet: Some(false),
                            tags: Some(vec!["mainnet".to_string()]),
                        },
                        chain_id: Some(1),
                        required_confirmations: Some(12),
                        status_check: None,
                        features: Some(vec!["eip1559".to_string()]),
                        symbol: Some("ETH".to_string()),
                        gas_price_cache: None,
                    };
                    Ok(Some(NetworkRepoModel {
                        id: "evm:mainnet".to_string(),
                        name: "mainnet".to_string(),
                        network_type: NetworkType::Evm,
                        config: NetworkConfigData::Evm(config),
                    }))
                });

            // Set up EVM transaction with the mocks
            let evm_transaction = EvmRelayerTransaction {
                relayer: relayer.clone(),
                provider: mock_provider,
                relayer_repository: Arc::new(mock_relayer),
                network_repository: Arc::new(mock_network),
                transaction_repository: Arc::new(mock_transaction),
                transaction_counter_service: Arc::new(counter_service),
                job_producer: Arc::new(mock_job_producer),
                price_calculator: mock_price_calculator,
                signer: mock_signer,
            };

            // Call cancel_transaction and verify it succeeds
            let result = evm_transaction.cancel_transaction(test_tx.clone()).await;
            assert!(result.is_ok());
            let cancelled_tx = result.unwrap();

            // Verify the cancellation transaction was properly created
            assert_eq!(cancelled_tx.id, "test-tx-id");
            // The tx keeps its active status until the NOOP mines; is_canceled excludes
            // it from active-status API views in the meantime.
            assert_eq!(cancelled_tx.status, TransactionStatus::Submitted);
            assert_eq!(cancelled_tx.is_canceled, Some(true));

            // Verify the network data was properly updated
            if let NetworkTransactionData::Evm(evm_data) = &cancelled_tx.network_data {
                assert_eq!(evm_data.nonce, Some(42)); // Same nonce as original
            } else {
                panic!("Expected EVM transaction data");
            }
        }

        // Test Case 3: Attempting to cancel a confirmed transaction (should fail)
        {
            // Create minimal mocks for failure case
            let mock_transaction = MockTransactionRepository::new();
            let mock_relayer = MockRelayerRepository::new();
            let mock_provider = MockEvmProviderTrait::new();
            let mock_signer = MockSigner::new();
            let mock_job_producer = MockJobProducerTrait::new();
            let mock_price_calculator = MockPriceCalculator::new();
            let counter_service = MockTransactionCounterTrait::new();

            // Create test relayer and confirmed transaction
            let relayer = create_test_relayer();
            let mut test_tx = create_test_transaction();
            test_tx.status = TransactionStatus::Confirmed;

            let mock_network = default_mock_network();

            // Set up EVM transaction with the mocks
            let evm_transaction = EvmRelayerTransaction {
                relayer: relayer.clone(),
                provider: mock_provider,
                relayer_repository: Arc::new(mock_relayer),
                network_repository: Arc::new(mock_network),
                transaction_repository: Arc::new(mock_transaction),
                transaction_counter_service: Arc::new(counter_service),
                job_producer: Arc::new(mock_job_producer),
                price_calculator: mock_price_calculator,
                signer: mock_signer,
            };

            // Call cancel_transaction and verify it fails
            let result = evm_transaction.cancel_transaction(test_tx.clone()).await;
            assert!(result.is_err());
            if let Err(TransactionError::ValidationError(msg)) = result {
                assert!(msg.contains("Invalid transaction state for cancel_transaction"));
            } else {
                panic!("Expected ValidationError");
            }
        }
    }

    #[tokio::test]
    async fn test_replace_transaction() {
        // Test Case: Replacing a submitted transaction with new gas price
        {
            // Create mocks for all dependencies
            let mut mock_transaction = MockTransactionRepository::new();
            let mock_relayer = MockRelayerRepository::new();
            let mut mock_provider = MockEvmProviderTrait::new();
            let mut mock_signer = MockSigner::new();
            let mut mock_job_producer = MockJobProducerTrait::new();
            let mut mock_price_calculator = MockPriceCalculator::new();
            let counter_service = MockTransactionCounterTrait::new();

            // Create test relayer and submitted transaction
            let relayer = create_test_relayer();
            let mut test_tx = create_test_transaction();
            test_tx.status = TransactionStatus::Submitted;
            test_tx.sent_at = Some(Utc::now().to_rfc3339());

            // Set up price calculator expectations for replacement
            mock_price_calculator
                .expect_get_transaction_price_params()
                .return_once(move |_, _| {
                    Ok(PriceParams {
                        gas_price: Some(40000000000), // 40 Gwei (higher than original)
                        max_fee_per_gas: None,
                        max_priority_fee_per_gas: None,
                        is_min_bumped: Some(true),
                        extra_fee: Some(U256::ZERO),
                        total_cost: U256::from(2001000000000000000u64), // 2 ETH + gas costs
                    })
                });

            // Signer should be called to sign the replacement transaction
            mock_signer.expect_sign_transaction().returning(|_| {
                Box::pin(ready(Ok(
                    crate::domain::relayer::SignTransactionResponse::Evm(
                        crate::domain::relayer::SignTransactionResponseEvm {
                            hash: "0xreplacement_hash".to_string(),
                            signature: crate::models::EvmTransactionDataSignature {
                                r: "r".to_string(),
                                s: "s".to_string(),
                                v: 1,
                                sig: "0xsignature".to_string(),
                            },
                            raw: vec![1, 2, 3],
                        },
                    ),
                )))
            });

            // Provider balance check should pass
            mock_provider
                .expect_get_balance()
                .with(eq("0xSender"))
                .returning(|_| Box::pin(ready(Ok(U256::from(3000000000000000000u64)))));

            // Transaction repository should update using update_network_data
            let test_tx_clone = test_tx.clone();
            mock_transaction
                .expect_partial_update_if_version()
                .returning(move |tx_id, _, update| {
                    let mut updated_tx = test_tx_clone.clone();
                    updated_tx.id = tx_id;
                    updated_tx.network_data = update.network_data.unwrap();
                    Ok(updated_tx)
                });

            // Job producer expectations
            mock_job_producer
                .expect_produce_submit_transaction_job()
                .returning(|_, _| Box::pin(ready(Ok(()))));
            mock_job_producer
                .expect_produce_send_notification_job()
                .returning(|_, _| Box::pin(ready(Ok(()))));

            // Network repository expectations for mempool check
            let mut mock_network = MockNetworkRepository::new();
            mock_network
                .expect_get_by_chain_id()
                .with(eq(NetworkType::Evm), eq(1))
                .returning(|_, _| {
                    use crate::config::{EvmNetworkConfig, NetworkConfigCommon};
                    use crate::models::{NetworkConfigData, NetworkRepoModel};

                    let config = EvmNetworkConfig {
                        common: NetworkConfigCommon {
                            network: "mainnet".to_string(),
                            from: None,
                            rpc_urls: Some(vec![crate::models::RpcConfig::new(
                                "https://rpc.example.com".to_string(),
                            )]),
                            explorer_urls: None,
                            average_blocktime_ms: Some(12000),
                            is_testnet: Some(false),
                            tags: Some(vec!["mainnet".to_string()]), // No "no-mempool" tag
                        },
                        chain_id: Some(1),
                        required_confirmations: Some(12),
                        status_check: None,
                        features: Some(vec!["eip1559".to_string()]),
                        symbol: Some("ETH".to_string()),
                        gas_price_cache: None,
                    };
                    Ok(Some(NetworkRepoModel {
                        id: "evm:mainnet".to_string(),
                        name: "mainnet".to_string(),
                        network_type: NetworkType::Evm,
                        config: NetworkConfigData::Evm(config),
                    }))
                });

            // Set up EVM transaction with the mocks
            let evm_transaction = EvmRelayerTransaction {
                relayer: relayer.clone(),
                provider: mock_provider,
                relayer_repository: Arc::new(mock_relayer),
                network_repository: Arc::new(mock_network),
                transaction_repository: Arc::new(mock_transaction),
                transaction_counter_service: Arc::new(counter_service),
                job_producer: Arc::new(mock_job_producer),
                price_calculator: mock_price_calculator,
                signer: mock_signer,
            };

            // Create replacement request with speed-based pricing
            let replacement_request = NetworkTransactionRequest::Evm(EvmTransactionRequest {
                to: Some("0xNewRecipient".to_string()),
                value: U256::from(2000000000000000000u64), // 2 ETH
                data: Some("0xNewData".to_string()),
                gas_limit: Some(25000),
                gas_price: None, // Use speed-based pricing
                max_fee_per_gas: None,
                max_priority_fee_per_gas: None,
                speed: Some(Speed::Fast),
                valid_until: None,
            });

            // Call replace_transaction and verify it succeeds
            let result = evm_transaction
                .replace_transaction(test_tx.clone(), replacement_request)
                .await;
            if let Err(ref e) = result {
                eprintln!("Replace transaction failed with error: {e:?}");
            }
            assert!(result.is_ok());
            let replaced_tx = result.unwrap();

            // Verify the replacement was properly processed
            assert_eq!(replaced_tx.id, "test-tx-id");

            // Verify the network data was properly updated
            if let NetworkTransactionData::Evm(evm_data) = &replaced_tx.network_data {
                assert_eq!(evm_data.to, Some("0xNewRecipient".to_string()));
                assert_eq!(evm_data.value, U256::from(2000000000000000000u64));
                assert_eq!(evm_data.gas_price, Some(40000000000));
                assert_eq!(evm_data.gas_limit, Some(25000));
                assert!(evm_data.hash.is_some());
                assert!(evm_data.raw.is_some());
            } else {
                panic!("Expected EVM transaction data");
            }
        }

        // Test Case: Attempting to replace a confirmed transaction (should fail)
        {
            // Create minimal mocks for failure case
            let mock_transaction = MockTransactionRepository::new();
            let mock_relayer = MockRelayerRepository::new();
            let mock_provider = MockEvmProviderTrait::new();
            let mock_signer = MockSigner::new();
            let mock_job_producer = MockJobProducerTrait::new();
            let mock_price_calculator = MockPriceCalculator::new();
            let counter_service = MockTransactionCounterTrait::new();

            // Create test relayer and confirmed transaction
            let relayer = create_test_relayer();
            let mut test_tx = create_test_transaction();
            test_tx.status = TransactionStatus::Confirmed;

            let mock_network = default_mock_network();

            // Set up EVM transaction with the mocks
            let evm_transaction = EvmRelayerTransaction {
                relayer: relayer.clone(),
                provider: mock_provider,
                relayer_repository: Arc::new(mock_relayer),
                network_repository: Arc::new(mock_network),
                transaction_repository: Arc::new(mock_transaction),
                transaction_counter_service: Arc::new(counter_service),
                job_producer: Arc::new(mock_job_producer),
                price_calculator: mock_price_calculator,
                signer: mock_signer,
            };

            // Create dummy replacement request
            let replacement_request = NetworkTransactionRequest::Evm(EvmTransactionRequest {
                to: Some("0xNewRecipient".to_string()),
                value: U256::from(1000000000000000000u64),
                data: Some("0xData".to_string()),
                gas_limit: Some(21000),
                gas_price: Some(30000000000),
                max_fee_per_gas: None,
                max_priority_fee_per_gas: None,
                speed: Some(Speed::Fast),
                valid_until: None,
            });

            // Call replace_transaction and verify it fails
            let result = evm_transaction
                .replace_transaction(test_tx.clone(), replacement_request)
                .await;
            assert!(result.is_err());
            if let Err(TransactionError::ValidationError(msg)) = result {
                assert!(msg.contains("Invalid transaction state for replace_transaction"));
            } else {
                panic!("Expected ValidationError");
            }
        }
    }

    #[tokio::test]
    async fn test_estimate_tx_gas_limit_success() {
        let mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mock_signer = MockSigner::new();
        let mock_job_producer = MockJobProducerTrait::new();
        let mock_price_calculator = MockPriceCalculator::new();
        let counter_service = MockTransactionCounterTrait::new();
        let mock_network = default_mock_network();

        // Create test relayer and pending transaction
        let relayer = create_test_relayer_with_policy(RelayerEvmPolicy {
            gas_limit_estimation: Some(true),
            ..Default::default()
        });
        let evm_data = EvmTransactionData {
            from: "0x742d35Cc6634C0532925a3b844Bc454e4438f44e".to_string(),
            to: Some("0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed".to_string()),
            value: U256::from(1000000000000000000u128),
            data: Some("0x".to_string()),
            gas_limit: None,
            gas_price: Some(20_000_000_000),
            nonce: Some(1),
            chain_id: 1,
            hash: None,
            signature: None,
            speed: Some(Speed::Average),
            max_fee_per_gas: None,
            max_priority_fee_per_gas: None,
            raw: None,
        };

        // Mock provider to return 21000 as estimated gas
        mock_provider
            .expect_estimate_gas()
            .times(1)
            .returning(|_| Box::pin(async { Ok(21000) }));

        let transaction = EvmRelayerTransaction::new(
            relayer.clone(),
            mock_provider,
            Arc::new(mock_relayer),
            Arc::new(mock_network),
            Arc::new(mock_transaction),
            Arc::new(counter_service),
            Arc::new(mock_job_producer),
            mock_price_calculator,
            mock_signer,
        )
        .unwrap();

        let result = transaction
            .estimate_tx_gas_limit(&evm_data, &relayer.policies.get_evm_policy())
            .await;

        assert!(result.is_ok());
        // Expected: 21000 * 110 / 100 = 23100
        assert_eq!(result.unwrap(), 23100);
    }

    #[tokio::test]
    async fn test_estimate_tx_gas_limit_disabled() {
        let mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mock_signer = MockSigner::new();
        let mock_job_producer = MockJobProducerTrait::new();
        let mock_price_calculator = MockPriceCalculator::new();
        let counter_service = MockTransactionCounterTrait::new();
        let mock_network = default_mock_network();

        // Create test relayer and pending transaction
        let relayer = create_test_relayer_with_policy(RelayerEvmPolicy {
            gas_limit_estimation: Some(false),
            ..Default::default()
        });

        let evm_data = EvmTransactionData {
            from: "0x742d35Cc6634C0532925a3b844Bc454e4438f44e".to_string(),
            to: Some("0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed".to_string()),
            value: U256::from(1000000000000000000u128),
            data: Some("0x".to_string()),
            gas_limit: None,
            gas_price: Some(20_000_000_000),
            nonce: Some(1),
            chain_id: 1,
            hash: None,
            signature: None,
            speed: Some(Speed::Average),
            max_fee_per_gas: None,
            max_priority_fee_per_gas: None,
            raw: None,
        };

        // Provider should not be called when estimation is disabled
        mock_provider.expect_estimate_gas().times(0);

        let transaction = EvmRelayerTransaction::new(
            relayer.clone(),
            mock_provider,
            Arc::new(mock_relayer),
            Arc::new(mock_network),
            Arc::new(mock_transaction),
            Arc::new(counter_service),
            Arc::new(mock_job_producer),
            mock_price_calculator,
            mock_signer,
        )
        .unwrap();

        let result = transaction
            .estimate_tx_gas_limit(&evm_data, &relayer.policies.get_evm_policy())
            .await;

        assert_eq!(
            result.unwrap_err().to_string(),
            "Gas limit estimation is disabled"
        );
    }

    #[tokio::test]
    async fn test_estimate_tx_gas_limit_default_enabled() {
        let mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mock_signer = MockSigner::new();
        let mock_job_producer = MockJobProducerTrait::new();
        let mock_price_calculator = MockPriceCalculator::new();
        let counter_service = MockTransactionCounterTrait::new();
        let mock_network = default_mock_network();

        let relayer = create_test_relayer_with_policy(RelayerEvmPolicy {
            gas_limit_estimation: None, // Should default to true
            ..Default::default()
        });

        let evm_data = EvmTransactionData {
            from: "0x742d35Cc6634C0532925a3b844Bc454e4438f44e".to_string(),
            to: Some("0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed".to_string()),
            value: U256::from(1000000000000000000u128),
            data: Some("0x".to_string()),
            gas_limit: None,
            gas_price: Some(20_000_000_000),
            nonce: Some(1),
            chain_id: 1,
            hash: None,
            signature: None,
            speed: Some(Speed::Average),
            max_fee_per_gas: None,
            max_priority_fee_per_gas: None,
            raw: None,
        };

        // Mock provider to return 50000 as estimated gas
        mock_provider
            .expect_estimate_gas()
            .times(1)
            .returning(|_| Box::pin(async { Ok(50000) }));

        let transaction = EvmRelayerTransaction::new(
            relayer.clone(),
            mock_provider,
            Arc::new(mock_relayer),
            Arc::new(mock_network),
            Arc::new(mock_transaction),
            Arc::new(counter_service),
            Arc::new(mock_job_producer),
            mock_price_calculator,
            mock_signer,
        )
        .unwrap();

        let result = transaction
            .estimate_tx_gas_limit(&evm_data, &relayer.policies.get_evm_policy())
            .await;

        assert!(result.is_ok());
        // Expected: 50000 * 110 / 100 = 55000
        assert_eq!(result.unwrap(), 55000);
    }

    #[tokio::test]
    async fn test_estimate_tx_gas_limit_provider_error() {
        let mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mock_signer = MockSigner::new();
        let mock_job_producer = MockJobProducerTrait::new();
        let mock_price_calculator = MockPriceCalculator::new();
        let counter_service = MockTransactionCounterTrait::new();
        let mock_network = default_mock_network();

        let relayer = create_test_relayer_with_policy(RelayerEvmPolicy {
            gas_limit_estimation: Some(true),
            ..Default::default()
        });

        let evm_data = EvmTransactionData {
            from: "0x742d35Cc6634C0532925a3b844Bc454e4438f44e".to_string(),
            to: Some("0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed".to_string()),
            value: U256::from(1000000000000000000u128),
            data: Some("0x".to_string()),
            gas_limit: None,
            gas_price: Some(20_000_000_000),
            nonce: Some(1),
            chain_id: 1,
            hash: None,
            signature: None,
            speed: Some(Speed::Average),
            max_fee_per_gas: None,
            max_priority_fee_per_gas: None,
            raw: None,
        };

        // Mock provider to return an error
        mock_provider.expect_estimate_gas().times(1).returning(|_| {
            Box::pin(async {
                Err(crate::services::provider::ProviderError::Other(
                    "RPC error".to_string(),
                ))
            })
        });

        let transaction = EvmRelayerTransaction::new(
            relayer.clone(),
            mock_provider,
            Arc::new(mock_relayer),
            Arc::new(mock_network),
            Arc::new(mock_transaction),
            Arc::new(counter_service),
            Arc::new(mock_job_producer),
            mock_price_calculator,
            mock_signer,
        )
        .unwrap();

        let result = transaction
            .estimate_tx_gas_limit(&evm_data, &relayer.policies.get_evm_policy())
            .await;

        assert!(result.unwrap_err().to_string().contains("RPC error"));
    }

    #[tokio::test]
    async fn test_prepare_transaction_uses_gas_estimation_and_stores_result() {
        let mut mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mut mock_signer = MockSigner::new();
        let mut mock_job_producer = MockJobProducerTrait::new();
        let mut mock_price_calculator = MockPriceCalculator::new();
        let mut counter_service = MockTransactionCounterTrait::new();
        let mock_network = default_mock_network();

        // Create test relayer with gas limit estimation enabled
        let relayer = create_test_relayer_with_policy(RelayerEvmPolicy {
            gas_limit_estimation: Some(true),
            min_balance: Some(100000000000000000u128),
            ..Default::default()
        });

        // Create test transaction WITHOUT gas_limit (so estimation will be triggered)
        let mut test_tx = create_test_transaction();
        if let NetworkTransactionData::Evm(ref mut evm_data) = test_tx.network_data {
            evm_data.gas_limit = None; // This should trigger gas estimation
            evm_data.nonce = None; // This will be set by the counter service
        }

        // Expected estimated gas from provider
        const PROVIDER_GAS_ESTIMATE: u64 = 45000;
        const EXPECTED_GAS_WITH_BUFFER: u64 = 49500; // 45000 * 110 / 100

        // Mock provider to return specific gas estimate
        mock_provider
            .expect_estimate_gas()
            .times(1)
            .returning(move |_| Box::pin(async move { Ok(PROVIDER_GAS_ESTIMATE) }));

        // Mock provider for balance check
        mock_provider
            .expect_get_balance()
            .times(1)
            .returning(|_| Box::pin(async { Ok(U256::from(2000000000000000000u128)) })); // 2 ETH

        let price_params = PriceParams {
            gas_price: Some(20_000_000_000), // 20 Gwei
            max_fee_per_gas: None,
            max_priority_fee_per_gas: None,
            is_min_bumped: None,
            extra_fee: None,
            total_cost: U256::from(1900000000000000000u128), // 1.9 ETH total cost
        };

        // Mock price calculator
        mock_price_calculator
            .expect_get_transaction_price_params()
            .returning(move |_, _| Ok(price_params.clone()));

        // Mock transaction counter to return a nonce
        counter_service
            .expect_get_and_increment()
            .times(1)
            .returning(|_, _| Box::pin(async { Ok(42) }));

        // Mock signer to return a signed transaction
        mock_signer.expect_sign_transaction().returning(|_| {
            Box::pin(ready(Ok(
                crate::domain::relayer::SignTransactionResponse::Evm(
                    crate::domain::relayer::SignTransactionResponseEvm {
                        hash: "0xhash".to_string(),
                        signature: crate::models::EvmTransactionDataSignature {
                            r: "r".to_string(),
                            s: "s".to_string(),
                            v: 1,
                            sig: "0xsignature".to_string(),
                        },
                        raw: vec![1, 2, 3],
                    },
                ),
            )))
        });

        // Mock job producer to capture the submission job
        mock_job_producer
            .expect_produce_submit_transaction_job()
            .returning(|_, _| Box::pin(async { Ok(()) }));

        mock_job_producer
            .expect_produce_send_notification_job()
            .returning(|_, _| Box::pin(ready(Ok(()))));

        // Mock transaction repository partial_update calls
        // Note: prepare_transaction calls partial_update twice:
        // 1. Presign update (saves nonce before signing)
        // 2. Postsign update (saves signed data and marks as Sent)
        let expected_gas_limit = EXPECTED_GAS_WITH_BUFFER;

        let fresh_tx = test_tx.clone();
        mock_transaction
            .expect_get_by_id_on_primary()
            .returning(move |_| Ok(fresh_tx.clone()));
        let test_tx_clone = test_tx.clone();
        mock_transaction
            .expect_partial_update_if_version()
            .times(2)
            .returning(move |_, _, update| {
                let mut updated_tx = test_tx_clone.clone();

                // Apply the updates from the request
                if let Some(status) = &update.status {
                    updated_tx.status = status.clone();
                }
                if let Some(network_data) = &update.network_data {
                    updated_tx.network_data = network_data.clone();
                } else {
                    // If network_data is not being updated, ensure gas_limit is set
                    if let NetworkTransactionData::Evm(ref mut evm_data) = updated_tx.network_data {
                        if evm_data.gas_limit.is_none() {
                            evm_data.gas_limit = Some(expected_gas_limit);
                        }
                    }
                }
                if let Some(hashes) = &update.hashes {
                    updated_tx.hashes = hashes.clone();
                }

                Ok(updated_tx)
            });

        let transaction = EvmRelayerTransaction::new(
            relayer.clone(),
            mock_provider,
            Arc::new(mock_relayer),
            Arc::new(mock_network),
            Arc::new(mock_transaction),
            Arc::new(counter_service),
            Arc::new(mock_job_producer),
            mock_price_calculator,
            mock_signer,
        )
        .unwrap();

        // Call prepare_transaction
        let result = transaction.prepare_transaction(test_tx).await;

        // Verify the transaction was prepared successfully
        assert!(result.is_ok(), "prepare_transaction should succeed");
        let prepared_tx = result.unwrap();

        // Verify the final transaction has the estimated gas limit
        if let NetworkTransactionData::Evm(evm_data) = prepared_tx.network_data {
            assert_eq!(evm_data.gas_limit, Some(EXPECTED_GAS_WITH_BUFFER));
        } else {
            panic!("Expected EVM network data");
        }
    }

    #[tokio::test]
    async fn test_prepare_transaction_estimates_gas_for_contract_creation() {
        let mut mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mut mock_signer = MockSigner::new();
        let mut mock_job_producer = MockJobProducerTrait::new();
        let mut mock_price_calculator = MockPriceCalculator::new();
        let mut counter_service = MockTransactionCounterTrait::new();
        let mock_network = default_mock_network();

        let relayer = create_test_relayer_with_policy(RelayerEvmPolicy {
            gas_limit_estimation: Some(true),
            min_balance: Some(100000000000000000u128),
            ..Default::default()
        });

        let mut test_tx = create_test_transaction();
        if let NetworkTransactionData::Evm(ref mut evm_data) = test_tx.network_data {
            evm_data.to = None;
            evm_data.data = Some("0x6080604052348015600f57600080fd5b".to_string());
            evm_data.gas_limit = None;
            evm_data.nonce = None;
        }

        const PROVIDER_GAS_ESTIMATE: u64 = 1500000;
        const EXPECTED_GAS_WITH_BUFFER: u64 = 1650000;

        mock_provider
            .expect_estimate_gas()
            .withf(|tx| tx.to.is_none())
            .times(1)
            .returning(move |_| Box::pin(async move { Ok(PROVIDER_GAS_ESTIMATE) }));

        mock_provider
            .expect_get_balance()
            .times(1)
            .returning(|_| Box::pin(async { Ok(U256::from(2000000000000000000u128)) }));

        let price_params = PriceParams {
            gas_price: Some(20_000_000_000),
            max_fee_per_gas: None,
            max_priority_fee_per_gas: None,
            is_min_bumped: None,
            extra_fee: None,
            total_cost: U256::from(1900000000000000000u128),
        };

        mock_price_calculator
            .expect_get_transaction_price_params()
            .returning(move |_, _| Ok(price_params.clone()));

        counter_service
            .expect_get_and_increment()
            .times(1)
            .returning(|_, _| Box::pin(async { Ok(42) }));

        mock_signer.expect_sign_transaction().returning(|_| {
            Box::pin(ready(Ok(
                crate::domain::relayer::SignTransactionResponse::Evm(
                    crate::domain::relayer::SignTransactionResponseEvm {
                        hash: "0xhash".to_string(),
                        signature: crate::models::EvmTransactionDataSignature {
                            r: "r".to_string(),
                            s: "s".to_string(),
                            v: 1,
                            sig: "0xsignature".to_string(),
                        },
                        raw: vec![1, 2, 3],
                    },
                ),
            )))
        });

        mock_job_producer
            .expect_produce_submit_transaction_job()
            .returning(|_, _| Box::pin(async { Ok(()) }));

        mock_job_producer
            .expect_produce_send_notification_job()
            .returning(|_, _| Box::pin(ready(Ok(()))));

        let expected_gas_limit = EXPECTED_GAS_WITH_BUFFER;
        let fresh_tx = test_tx.clone();
        mock_transaction
            .expect_get_by_id_on_primary()
            .returning(move |_| Ok(fresh_tx.clone()));
        let test_tx_clone = test_tx.clone();
        mock_transaction
            .expect_partial_update_if_version()
            .times(2)
            .returning(move |_, _, update| {
                let mut updated_tx = test_tx_clone.clone();

                if let Some(status) = &update.status {
                    updated_tx.status = status.clone();
                }
                if let Some(network_data) = &update.network_data {
                    updated_tx.network_data = network_data.clone();
                } else if let NetworkTransactionData::Evm(ref mut evm_data) =
                    updated_tx.network_data
                {
                    if evm_data.gas_limit.is_none() {
                        evm_data.gas_limit = Some(expected_gas_limit);
                    }
                }
                if let Some(hashes) = &update.hashes {
                    updated_tx.hashes = hashes.clone();
                }

                Ok(updated_tx)
            });

        let transaction = EvmRelayerTransaction::new(
            relayer,
            mock_provider,
            Arc::new(mock_relayer),
            Arc::new(mock_network),
            Arc::new(mock_transaction),
            Arc::new(counter_service),
            Arc::new(mock_job_producer),
            mock_price_calculator,
            mock_signer,
        )
        .unwrap();

        let result = transaction.prepare_transaction(test_tx).await;

        assert!(result.is_ok(), "prepare_transaction should succeed");
        let prepared_tx = result.unwrap();

        if let NetworkTransactionData::Evm(evm_data) = prepared_tx.network_data {
            assert_eq!(evm_data.to, None);
            assert_eq!(evm_data.gas_limit, Some(EXPECTED_GAS_WITH_BUFFER));
        } else {
            panic!("Expected EVM network data");
        }
    }

    #[test]
    fn test_describe_estimation_error_revert_data() {
        let revert = |data| ProviderError::RpcErrorCode {
            code: 3,
            message: "execution reverted".to_string(),
            data,
        };
        let custom_error = revert(Some(serde_json::json!("0x1425ea42")));

        let with_data = describe_estimation_error(&custom_error, true);
        assert!(with_data.contains("execution reverted"), "{with_data}");
        assert!(
            with_data.ends_with("(revert_data: 0x1425ea42)"),
            "{with_data}"
        );

        // Disabled by policy, absent, empty or not hex: only the message is kept.
        assert!(!describe_estimation_error(&custom_error, false).contains("revert_data"));
        for data in [
            None,
            Some(serde_json::json!("0x")),
            Some(serde_json::json!("0xé")),
            Some(serde_json::json!({"a": 1})),
        ] {
            assert!(!describe_estimation_error(&revert(data), true).contains("revert_data"));
        }
    }

    #[test]
    fn test_describe_estimation_error_is_bounded() {
        let error = ProviderError::Other("é".repeat(MAX_ESTIMATION_ERROR_LEN * 2));
        let described = describe_estimation_error(&error, true);
        assert!(described.chars().count() < MAX_ESTIMATION_ERROR_LEN + 50);
    }

    #[tokio::test]
    async fn test_prepare_transaction_fails_when_estimation_fails_and_balance_is_too_low() {
        let mut mock_transaction = MockTransactionRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mut mock_job_producer = MockJobProducerTrait::new();
        let mut counter_service = MockTransactionCounterTrait::new();

        mock_provider.expect_estimate_gas().times(1).returning(|_| {
            Box::pin(ready(Err(ProviderError::RpcErrorCode {
                code: -32000,
                message: "insufficient funds for transfer".to_string(),
                data: None,
            })))
        });
        // Less than the 1 ETH value.
        mock_provider
            .expect_get_balance()
            .times(1)
            .returning(|_| Box::pin(ready(Ok(U256::from(1000u64)))));
        counter_service.expect_get_and_increment().times(0);

        let test_tx = create_tx_requiring_gas_estimation();
        let mut stored_tx = test_tx.clone();
        mock_transaction
            .expect_partial_update_if_version()
            .times(1)
            .returning(move |_, _, update| {
                stored_tx.apply_partial_update(update);
                Ok(stored_tx.clone())
            });
        mock_job_producer
            .expect_produce_send_notification_job()
            .returning(|_, _| Box::pin(ready(Ok(()))));

        let transaction = EvmRelayerTransaction::new(
            create_test_relayer(),
            mock_provider,
            Arc::new(MockRelayerRepository::new()),
            Arc::new(default_mock_network()),
            Arc::new(mock_transaction),
            Arc::new(counter_service),
            Arc::new(mock_job_producer),
            MockPriceCalculator::new(),
            MockSigner::new(),
        )
        .unwrap();

        let failed_tx = transaction
            .prepare_transaction(test_tx)
            .await
            .expect("a permanent failure must not be retried");

        assert_eq!(failed_tx.status, TransactionStatus::Failed);
        let reason = failed_tx.status_reason.unwrap();
        assert!(
            reason.to_lowercase().contains("insufficient balance"),
            "{reason}"
        );
    }

    /// Builds a pending contract call without a gas limit or nonce.
    fn create_tx_requiring_gas_estimation() -> TransactionRepoModel {
        let mut tx = create_test_transaction();
        if let NetworkTransactionData::Evm(ref mut evm_data) = tx.network_data {
            evm_data.data = Some("0x12345678".to_string());
            evm_data.gas_limit = None;
            evm_data.nonce = None;
        }
        tx
    }

    #[tokio::test]
    async fn test_prepare_transaction_returns_error_when_gas_estimation_fails() {
        let mut mock_transaction = MockTransactionRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mut mock_signer = MockSigner::new();
        let mut mock_job_producer = MockJobProducerTrait::new();
        let mut mock_price_calculator = MockPriceCalculator::new();
        let mut counter_service = MockTransactionCounterTrait::new();

        mock_provider
            .expect_estimate_gas()
            .times(1)
            .returning(|_| Box::pin(async { Err(ProviderError::Timeout) }));
        mock_provider
            .expect_get_balance()
            .times(1)
            .returning(|_| Box::pin(ready(Ok(U256::from(2000000000000000000u128)))));

        // Nothing may be priced, stored, signed or sent without a gas limit.
        mock_price_calculator
            .expect_get_transaction_price_params()
            .times(0);
        counter_service.expect_get_and_increment().times(0);
        mock_transaction.expect_partial_update_if_version().times(0);
        mock_signer.expect_sign_transaction().times(0);
        mock_job_producer
            .expect_produce_submit_transaction_job()
            .times(0);

        let transaction = EvmRelayerTransaction::new(
            create_test_relayer(),
            mock_provider,
            Arc::new(MockRelayerRepository::new()),
            Arc::new(default_mock_network()),
            Arc::new(mock_transaction),
            Arc::new(counter_service),
            Arc::new(mock_job_producer),
            mock_price_calculator,
            mock_signer,
        )
        .unwrap();

        let error = transaction
            .prepare_transaction(create_tx_requiring_gas_estimation())
            .await
            .expect_err("a failed gas estimate must fail the prepare step");

        assert!(
            matches!(&error, TransactionError::UnexpectedError(msg) if msg.contains("Failed to estimate gas")),
            "unexpected error: {error:?}"
        );
        assert!(error.is_transient(), "the job must be able to retry");
    }

    #[tokio::test]
    async fn test_prepare_transaction_retry_uses_estimate_after_failed_estimation() {
        let mut mock_transaction = MockTransactionRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mut mock_signer = MockSigner::new();
        let mut mock_job_producer = MockJobProducerTrait::new();
        let mut mock_price_calculator = MockPriceCalculator::new();
        let mut counter_service = MockTransactionCounterTrait::new();
        let test_tx = create_tx_requiring_gas_estimation();

        // The first estimate fails, the retry needs more than the old 200k default.
        let mut attempts = 0;
        mock_provider
            .expect_estimate_gas()
            .times(2)
            .returning(move |_| {
                attempts += 1;
                let result = if attempts == 1 {
                    Err(ProviderError::Timeout)
                } else {
                    Ok(500_000)
                };
                Box::pin(ready(result))
            });
        mock_provider
            .expect_get_balance()
            .times(2)
            .returning(|_| Box::pin(ready(Ok(U256::from(2000000000000000000u128)))));

        mock_price_calculator
            .expect_get_transaction_price_params()
            .times(1)
            .returning(|_, _| {
                Ok(PriceParams {
                    gas_price: Some(20_000_000_000),
                    max_fee_per_gas: None,
                    max_priority_fee_per_gas: None,
                    is_min_bumped: None,
                    extra_fee: None,
                    total_cost: U256::from(1000000000000000000u128),
                })
            });
        counter_service
            .expect_get_and_increment()
            .times(1)
            .returning(|_, _| Box::pin(ready(Ok(42))));
        mock_signer
            .expect_sign_transaction()
            .times(1)
            .returning(|_| {
                Box::pin(ready(Ok(
                    crate::domain::relayer::SignTransactionResponse::Evm(
                        crate::domain::relayer::SignTransactionResponseEvm {
                            hash: "0xhash".to_string(),
                            signature: crate::models::EvmTransactionDataSignature {
                                r: "r".to_string(),
                                s: "s".to_string(),
                                v: 1,
                                sig: "0xsignature".to_string(),
                            },
                            raw: vec![1, 2, 3],
                        },
                    ),
                )))
            });
        mock_job_producer
            .expect_produce_submit_transaction_job()
            .times(1)
            .returning(|_, _| Box::pin(ready(Ok(()))));
        mock_job_producer
            .expect_produce_send_notification_job()
            .returning(|_, _| Box::pin(ready(Ok(()))));

        let fresh_tx = test_tx.clone();
        mock_transaction
            .expect_get_by_id_on_primary()
            .returning(move |_| Ok(fresh_tx.clone()));
        let mut stored_tx = test_tx.clone();
        mock_transaction
            .expect_partial_update_if_version()
            .times(2)
            .returning(move |_, _, update| {
                stored_tx.apply_partial_update(update);
                Ok(stored_tx.clone())
            });

        let transaction = EvmRelayerTransaction::new(
            create_test_relayer(),
            mock_provider,
            Arc::new(MockRelayerRepository::new()),
            Arc::new(default_mock_network()),
            Arc::new(mock_transaction),
            Arc::new(counter_service),
            Arc::new(mock_job_producer),
            mock_price_calculator,
            mock_signer,
        )
        .unwrap();

        assert!(transaction
            .prepare_transaction(test_tx.clone())
            .await
            .is_err());

        let prepared_tx = transaction
            .prepare_transaction(test_tx)
            .await
            .expect("the retry should succeed");

        assert_eq!(prepared_tx.status, TransactionStatus::Sent);
        let evm_data = prepared_tx.network_data.get_evm_transaction_data().unwrap();
        // 500_000 plus the 10% buffer
        assert_eq!(evm_data.gas_limit, Some(550_000));
    }

    #[test]
    fn test_is_already_submitted_error_detection() {
        // Test "already known" variants
        assert!(DefaultEvmTransaction::is_already_submitted_error(
            &"already known"
        ));
        assert!(DefaultEvmTransaction::is_already_submitted_error(
            &"Transaction already known"
        ));
        assert!(DefaultEvmTransaction::is_already_submitted_error(
            &"Error: already known"
        ));

        // Test "nonce too low" variants
        assert!(DefaultEvmTransaction::is_already_submitted_error(
            &"nonce too low"
        ));
        assert!(DefaultEvmTransaction::is_already_submitted_error(
            &"Nonce Too Low"
        ));
        assert!(DefaultEvmTransaction::is_already_submitted_error(
            &"Error: nonce too low"
        ));

        // Test "nonce is too low" variants (some providers use this wording)
        assert!(DefaultEvmTransaction::is_already_submitted_error(
            &"nonce is too low"
        ));
        assert!(DefaultEvmTransaction::is_already_submitted_error(
            &"Error: nonce is too low"
        ));

        // Test "known transaction" variants (Besu)
        assert!(DefaultEvmTransaction::is_already_submitted_error(
            &"known transaction"
        ));
        assert!(DefaultEvmTransaction::is_already_submitted_error(
            &"Known Transaction"
        ));

        // Test "replacement transaction underpriced" variants
        assert!(DefaultEvmTransaction::is_already_submitted_error(
            &"replacement transaction underpriced"
        ));
        assert!(DefaultEvmTransaction::is_already_submitted_error(
            &"Replacement Transaction Underpriced"
        ));

        // Test "same hash was already imported" (OpenEthereum)
        assert!(DefaultEvmTransaction::is_already_submitted_error(
            &"same hash was already imported"
        ));

        // Test non-matching errors
        assert!(!DefaultEvmTransaction::is_already_submitted_error(
            &"insufficient funds"
        ));
        assert!(!DefaultEvmTransaction::is_already_submitted_error(
            &"execution reverted"
        ));
        assert!(!DefaultEvmTransaction::is_already_submitted_error(
            &"gas too low"
        ));
        assert!(!DefaultEvmTransaction::is_already_submitted_error(
            &"timeout"
        ));
        // "unknown transaction" must NOT match "known transaction"
        assert!(!DefaultEvmTransaction::is_already_submitted_error(
            &"Unknown transaction status"
        ));
    }

    /// Test submit_transaction with "already known" error in Sent status
    /// This should treat the error as success and update to Submitted
    #[tokio::test]
    async fn test_submit_transaction_already_known_error_from_sent() {
        let mut mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mock_signer = MockSigner::new();
        let mut mock_job_producer = MockJobProducerTrait::new();
        let mock_price_calculator = MockPriceCalculator::new();
        let counter_service = MockTransactionCounterTrait::new();
        let mock_network = default_mock_network();

        let relayer = create_test_relayer();
        let mut test_tx = create_test_transaction();
        test_tx.status = TransactionStatus::Sent;
        test_tx.sent_at = Some(Utc::now().to_rfc3339());
        test_tx.network_data = NetworkTransactionData::Evm(EvmTransactionData {
            nonce: Some(42),
            hash: Some("0xhash".to_string()),
            raw: Some(vec![1, 2, 3]),
            ..test_tx.network_data.get_evm_transaction_data().unwrap()
        });

        // Provider returns "already known" error
        mock_provider
            .expect_send_raw_transaction()
            .times(1)
            .returning(|_| {
                Box::pin(async {
                    Err(crate::services::provider::ProviderError::Other(
                        "already known: transaction already in mempool".to_string(),
                    ))
                })
            });

        expect_release_write(&mut mock_transaction, &test_tx);

        // Should still update to Submitted status
        let test_tx_clone = test_tx.clone();
        mock_transaction
            .expect_partial_update_if_version()
            .times(1)
            .withf(|_, _, update| update.status == Some(TransactionStatus::Submitted))
            .returning(move |_, _, update| {
                let mut updated_tx = test_tx_clone.clone();
                updated_tx.status = update.status.unwrap();
                updated_tx.sent_at = update.sent_at.clone();
                Ok(updated_tx)
            });

        mock_job_producer
            .expect_produce_send_notification_job()
            .times(1)
            .returning(|_, _| Box::pin(ready(Ok(()))));

        let evm_transaction = EvmRelayerTransaction {
            relayer: relayer.clone(),
            provider: mock_provider,
            relayer_repository: Arc::new(mock_relayer),
            network_repository: Arc::new(mock_network),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(counter_service),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: mock_price_calculator,
            signer: mock_signer,
        };

        let result = evm_transaction.submit_transaction(test_tx).await;
        assert!(result.is_ok());
        let updated_tx = result.unwrap();
        assert_eq!(updated_tx.status, TransactionStatus::Submitted);
    }

    /// Test submit_transaction with real error (not "already known") should fail
    #[tokio::test]
    async fn test_submit_transaction_real_error_fails() {
        let mut mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mock_signer = MockSigner::new();
        let mock_job_producer = MockJobProducerTrait::new();
        let mock_price_calculator = MockPriceCalculator::new();
        let counter_service = MockTransactionCounterTrait::new();
        let mock_network = default_mock_network();

        let relayer = create_test_relayer();
        let mut test_tx = create_test_transaction();
        test_tx.status = TransactionStatus::Sent;
        test_tx.network_data = NetworkTransactionData::Evm(EvmTransactionData {
            raw: Some(vec![1, 2, 3]),
            ..test_tx.network_data.get_evm_transaction_data().unwrap()
        });

        // Provider returns a real error
        mock_provider
            .expect_send_raw_transaction()
            .times(1)
            .returning(|_| {
                Box::pin(async {
                    Err(crate::services::provider::ProviderError::Other(
                        "insufficient funds for gas * price + value".to_string(),
                    ))
                })
            });

        expect_release_write(&mut mock_transaction, &test_tx);

        let evm_transaction = EvmRelayerTransaction {
            relayer: relayer.clone(),
            provider: mock_provider,
            relayer_repository: Arc::new(mock_relayer),
            network_repository: Arc::new(mock_network),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(counter_service),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: mock_price_calculator,
            signer: mock_signer,
        };

        let result = evm_transaction.submit_transaction(test_tx).await;
        assert!(result.is_err());
    }

    /// Test resubmit_transaction when transaction is already submitted
    /// Keeps the saved candidate and the previous hash.
    #[tokio::test]
    async fn test_resubmit_transaction_already_submitted_keeps_both_hashes() {
        let mut mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mut mock_signer = MockSigner::new();
        let mock_job_producer = MockJobProducerTrait::new();
        let mut mock_price_calculator = MockPriceCalculator::new();
        let counter_service = MockTransactionCounterTrait::new();
        let mut mock_network = default_mock_network();

        let relayer = create_test_relayer();
        let mut test_tx = create_test_transaction();
        test_tx.status = TransactionStatus::Submitted;
        test_tx.sent_at = Some(Utc::now().to_rfc3339());
        let original_hash = "0xoriginal_hash".to_string();
        test_tx.network_data = NetworkTransactionData::Evm(EvmTransactionData {
            nonce: Some(42),
            hash: Some(original_hash.clone()),
            raw: Some(vec![1, 2, 3]),
            ..test_tx.network_data.get_evm_transaction_data().unwrap()
        });
        test_tx.hashes = vec![original_hash.clone()];

        // Price calculator returns bumped price
        mock_price_calculator
            .expect_calculate_bumped_gas_price()
            .times(1)
            .returning(|_, _, _| {
                Ok(PriceParams {
                    gas_price: Some(25000000000), // 25% bump
                    max_fee_per_gas: None,
                    max_priority_fee_per_gas: None,
                    is_min_bumped: Some(true),
                    extra_fee: None,
                    total_cost: U256::from(525000000000000u64),
                })
            });

        // Balance check passes
        mock_provider
            .expect_get_balance()
            .times(1)
            .returning(|_| Box::pin(async { Ok(U256::from(1000000000000000000u64)) }));

        // Signer creates new transaction with new hash
        mock_signer
            .expect_sign_transaction()
            .times(1)
            .returning(|_| {
                Box::pin(ready(Ok(
                    crate::domain::relayer::SignTransactionResponse::Evm(
                        crate::domain::relayer::SignTransactionResponseEvm {
                            hash: "0xcandidate_hash".to_string(),
                            signature: crate::models::EvmTransactionDataSignature {
                                r: "r".to_string(),
                                s: "s".to_string(),
                                v: 1,
                                sig: "0xsignature".to_string(),
                            },
                            raw: vec![4, 5, 6],
                        },
                    ),
                )))
            });

        // Provider returns "already known" - transaction is already in mempool
        mock_provider
            .expect_send_raw_transaction()
            .times(1)
            .returning(|_| {
                Box::pin(async {
                    Err(crate::services::provider::ProviderError::Other(
                        "already known: transaction with same nonce already in mempool".to_string(),
                    ))
                })
            });

        // Save the candidate, then record the send result.
        test_tx.priced_at = Some((Utc::now() - chrono::Duration::hours(1)).to_rfc3339());
        test_tx.sent_at = test_tx.priced_at.clone();
        expect_lifecycle_updates(&mut mock_transaction, &test_tx, 2);

        mock_network.expect_get_by_chain_id().returning(|_, _| {
            Ok(Some(
                super::super::status::tests::create_test_network_model(),
            ))
        });

        let evm_transaction = EvmRelayerTransaction {
            relayer: relayer.clone(),
            provider: mock_provider,
            relayer_repository: Arc::new(mock_relayer),
            network_repository: Arc::new(mock_network),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(counter_service),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: mock_price_calculator,
            signer: mock_signer,
        };

        let result = evm_transaction.resubmit_transaction(test_tx.clone()).await;
        assert!(result.is_ok());
        let updated_tx = result.unwrap();

        // The signed candidate is saved even when the node reports already known.
        if let NetworkTransactionData::Evm(evm_data) = &updated_tx.network_data {
            assert_eq!(evm_data.hash, Some("0xcandidate_hash".to_string()));
        } else {
            panic!("Expected EVM network data");
        }
    }

    /// Test submit_transaction with database update failure
    /// Transaction is on-chain, but DB update fails - should return Ok with original tx
    #[tokio::test]
    async fn test_submit_transaction_db_failure_after_blockchain_success() {
        let mut mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mock_signer = MockSigner::new();
        let mut mock_job_producer = MockJobProducerTrait::new();
        let mock_price_calculator = MockPriceCalculator::new();
        let counter_service = MockTransactionCounterTrait::new();
        let mock_network = default_mock_network();

        let relayer = create_test_relayer();
        let mut test_tx = create_test_transaction();
        test_tx.status = TransactionStatus::Sent;
        test_tx.network_data = NetworkTransactionData::Evm(EvmTransactionData {
            raw: Some(vec![1, 2, 3]),
            ..test_tx.network_data.get_evm_transaction_data().unwrap()
        });

        // Provider succeeds
        mock_provider
            .expect_send_raw_transaction()
            .times(1)
            .returning(|_| Box::pin(async { Ok("0xsubmitted_hash".to_string()) }));

        expect_release_write(&mut mock_transaction, &test_tx);

        // But database update fails
        mock_transaction
            .expect_partial_update_if_version()
            .times(1)
            .returning(|_, _, _| {
                Err(crate::models::RepositoryError::UnexpectedError(
                    "Redis timeout".to_string(),
                ))
            });

        // Notification will still be sent (with original tx data)
        mock_job_producer
            .expect_produce_send_notification_job()
            .times(1)
            .returning(|_, _| Box::pin(ready(Ok(()))));

        let evm_transaction = EvmRelayerTransaction {
            relayer: relayer.clone(),
            provider: mock_provider,
            relayer_repository: Arc::new(mock_relayer),
            network_repository: Arc::new(mock_network),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(counter_service),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: mock_price_calculator,
            signer: mock_signer,
        };

        let result = evm_transaction.submit_transaction(test_tx.clone()).await;
        // Should return Ok (transaction is on-chain, don't retry)
        assert!(result.is_ok());
        let returned_tx = result.unwrap();
        // Keep the released record when the post-send write fails.
        assert_eq!(returned_tx.id, test_tx.id);
        assert_eq!(returned_tx.status, TransactionStatus::Submitted); // Released before send
    }

    /// Test send_transaction_resend_job success
    #[tokio::test]
    async fn test_send_transaction_resend_job_success() {
        let mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mock_provider = MockEvmProviderTrait::new();
        let mock_signer = MockSigner::new();
        let mut mock_job_producer = MockJobProducerTrait::new();
        let mock_price_calculator = MockPriceCalculator::new();
        let counter_service = MockTransactionCounterTrait::new();
        let mock_network = default_mock_network();

        let relayer = create_test_relayer();
        let test_tx = create_test_transaction();

        // Expect produce_submit_transaction_job to be called with resend job
        mock_job_producer
            .expect_produce_submit_transaction_job()
            .times(1)
            .withf(|job, delay| {
                // Verify it's a resend job with correct IDs
                job.transaction_id == "test-tx-id"
                    && job.relayer_id == "test-relayer-id"
                    && matches!(job.command, crate::jobs::TransactionCommand::Resend)
                    && delay.is_none()
            })
            .returning(|_, _| Box::pin(ready(Ok(()))));

        let evm_transaction = EvmRelayerTransaction {
            relayer: relayer.clone(),
            provider: mock_provider,
            relayer_repository: Arc::new(mock_relayer),
            network_repository: Arc::new(mock_network),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(counter_service),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: mock_price_calculator,
            signer: mock_signer,
        };

        let result = evm_transaction.send_transaction_resend_job(&test_tx).await;
        assert!(result.is_ok());
    }

    /// Test send_transaction_resend_job failure
    #[tokio::test]
    async fn test_send_transaction_resend_job_failure() {
        let mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mock_provider = MockEvmProviderTrait::new();
        let mock_signer = MockSigner::new();
        let mut mock_job_producer = MockJobProducerTrait::new();
        let mock_price_calculator = MockPriceCalculator::new();
        let counter_service = MockTransactionCounterTrait::new();
        let mock_network = default_mock_network();

        let relayer = create_test_relayer();
        let test_tx = create_test_transaction();

        // Job producer returns an error
        mock_job_producer
            .expect_produce_submit_transaction_job()
            .times(1)
            .returning(|_, _| {
                Box::pin(ready(Err(crate::jobs::JobProducerError::QueueError(
                    "Job queue is full".to_string(),
                ))))
            });

        let evm_transaction = EvmRelayerTransaction {
            relayer: relayer.clone(),
            provider: mock_provider,
            relayer_repository: Arc::new(mock_relayer),
            network_repository: Arc::new(mock_network),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(counter_service),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: mock_price_calculator,
            signer: mock_signer,
        };

        let result = evm_transaction.send_transaction_resend_job(&test_tx).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        match err {
            TransactionError::UnexpectedError(msg) => {
                assert!(msg.contains("Failed to produce resend job"));
            }
            _ => panic!("Expected UnexpectedError"),
        }
    }

    /// Test send_transaction_request_job success
    #[tokio::test]
    async fn test_send_transaction_request_job_success() {
        let mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mock_provider = MockEvmProviderTrait::new();
        let mock_signer = MockSigner::new();
        let mut mock_job_producer = MockJobProducerTrait::new();
        let mock_price_calculator = MockPriceCalculator::new();
        let counter_service = MockTransactionCounterTrait::new();
        let mock_network = default_mock_network();

        let relayer = create_test_relayer();
        let test_tx = create_test_transaction();

        // Expect produce_transaction_request_job to be called
        mock_job_producer
            .expect_produce_transaction_request_job()
            .times(1)
            .withf(|job, delay| {
                // Verify correct transaction ID and relayer ID
                job.transaction_id == "test-tx-id"
                    && job.relayer_id == "test-relayer-id"
                    && delay.is_none()
            })
            .returning(|_, _| Box::pin(ready(Ok(()))));

        let evm_transaction = EvmRelayerTransaction {
            relayer: relayer.clone(),
            provider: mock_provider,
            relayer_repository: Arc::new(mock_relayer),
            network_repository: Arc::new(mock_network),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(counter_service),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: mock_price_calculator,
            signer: mock_signer,
        };

        let result = evm_transaction.send_transaction_request_job(&test_tx).await;
        assert!(result.is_ok());
    }

    /// Test send_transaction_request_job failure
    #[tokio::test]
    async fn test_send_transaction_request_job_failure() {
        let mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mock_provider = MockEvmProviderTrait::new();
        let mock_signer = MockSigner::new();
        let mut mock_job_producer = MockJobProducerTrait::new();
        let mock_price_calculator = MockPriceCalculator::new();
        let counter_service = MockTransactionCounterTrait::new();
        let mock_network = default_mock_network();

        let relayer = create_test_relayer();
        let test_tx = create_test_transaction();

        // Job producer returns an error
        mock_job_producer
            .expect_produce_transaction_request_job()
            .times(1)
            .returning(|_, _| {
                Box::pin(ready(Err(crate::jobs::JobProducerError::QueueError(
                    "Redis connection failed".to_string(),
                ))))
            });

        let evm_transaction = EvmRelayerTransaction {
            relayer: relayer.clone(),
            provider: mock_provider,
            relayer_repository: Arc::new(mock_relayer),
            network_repository: Arc::new(mock_network),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(counter_service),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: mock_price_calculator,
            signer: mock_signer,
        };

        let result = evm_transaction.send_transaction_request_job(&test_tx).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        match err {
            TransactionError::UnexpectedError(msg) => {
                assert!(msg.contains("Failed to produce request job"));
            }
            _ => panic!("Expected UnexpectedError"),
        }
    }

    /// Test resubmit_transaction successfully transitions from Sent to Submitted status
    #[tokio::test]
    async fn test_resubmit_transaction_sent_to_submitted() {
        let mut mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mut mock_signer = MockSigner::new();
        let mock_job_producer = MockJobProducerTrait::new();
        let mut mock_price_calculator = MockPriceCalculator::new();
        let counter_service = MockTransactionCounterTrait::new();
        let mut mock_network = default_mock_network();

        let relayer = create_test_relayer();
        let mut test_tx = create_test_transaction();
        test_tx.status = TransactionStatus::Sent;
        test_tx.sent_at = Some(Utc::now().to_rfc3339());
        let original_hash = "0xoriginal_hash".to_string();
        test_tx.network_data = NetworkTransactionData::Evm(EvmTransactionData {
            nonce: Some(42),
            hash: Some(original_hash.clone()),
            raw: Some(vec![1, 2, 3]),
            gas_price: Some(20000000000), // 20 Gwei
            ..test_tx.network_data.get_evm_transaction_data().unwrap()
        });
        test_tx.hashes = vec![original_hash.clone()];

        // Price calculator returns bumped price
        mock_price_calculator
            .expect_calculate_bumped_gas_price()
            .times(1)
            .returning(|_, _, _| {
                Ok(PriceParams {
                    gas_price: Some(25000000000), // 25 Gwei (25% bump)
                    max_fee_per_gas: None,
                    max_priority_fee_per_gas: None,
                    is_min_bumped: Some(true),
                    extra_fee: None,
                    total_cost: U256::from(525000000000000u64),
                })
            });

        // Mock balance check
        mock_provider
            .expect_get_balance()
            .returning(|_| Box::pin(ready(Ok(U256::from(1000000000000000000u64)))));

        // Mock signer to return new signed transaction
        mock_signer.expect_sign_transaction().returning(|_| {
            Box::pin(ready(Ok(
                crate::domain::relayer::SignTransactionResponse::Evm(
                    crate::domain::relayer::SignTransactionResponseEvm {
                        hash: "0xnew_hash".to_string(),
                        signature: crate::models::EvmTransactionDataSignature {
                            r: "r".to_string(),
                            s: "s".to_string(),
                            v: 1,
                            sig: "0xsignature".to_string(),
                        },
                        raw: vec![4, 5, 6],
                    },
                ),
            )))
        });

        // Provider successfully sends the resubmitted transaction
        mock_provider
            .expect_send_raw_transaction()
            .times(1)
            .returning(|_| Box::pin(async { Ok("0xnew_hash".to_string()) }));

        // Should update to Submitted status with new hash
        test_tx.priced_at = Some((Utc::now() - chrono::Duration::hours(1)).to_rfc3339());
        test_tx.sent_at = test_tx.priced_at.clone();
        expect_lifecycle_updates(&mut mock_transaction, &test_tx, 2);

        mock_network.expect_get_by_chain_id().returning(|_, _| {
            Ok(Some(
                super::super::status::tests::create_test_network_model(),
            ))
        });

        let evm_transaction = EvmRelayerTransaction {
            relayer: relayer.clone(),
            provider: mock_provider,
            relayer_repository: Arc::new(mock_relayer),
            network_repository: Arc::new(mock_network),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(counter_service),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: mock_price_calculator,
            signer: mock_signer,
        };

        let result = evm_transaction.resubmit_transaction(test_tx.clone()).await;
        assert!(result.is_ok(), "Expected Ok, got: {result:?}");
        let updated_tx = result.unwrap();
        assert_eq!(
            updated_tx.status,
            TransactionStatus::Submitted,
            "Transaction status should transition from Sent to Submitted"
        );
    }

    #[test]
    fn test_classify_submission_error_nonce_too_low() {
        assert_eq!(
            DefaultEvmTransaction::classify_submission_error(&"nonce too low"),
            SubmissionErrorKind::NonceTooLow
        );
        assert_eq!(
            DefaultEvmTransaction::classify_submission_error(&"Nonce Too Low"),
            SubmissionErrorKind::NonceTooLow
        );
        assert_eq!(
            DefaultEvmTransaction::classify_submission_error(&"nonce is too low"),
            SubmissionErrorKind::NonceTooLow
        );
    }

    #[test]
    fn test_classify_submission_error_already_known() {
        assert_eq!(
            DefaultEvmTransaction::classify_submission_error(&"already known"),
            SubmissionErrorKind::AlreadyKnown
        );
        assert_eq!(
            DefaultEvmTransaction::classify_submission_error(&"known transaction"),
            SubmissionErrorKind::AlreadyKnown
        );
        assert_eq!(
            DefaultEvmTransaction::classify_submission_error(&"same hash was already imported"),
            SubmissionErrorKind::AlreadyKnown
        );
        // "unknown transaction" must NOT match
        assert!(matches!(
            DefaultEvmTransaction::classify_submission_error(&"unknown transaction"),
            SubmissionErrorKind::Other(_)
        ));
    }

    #[test]
    fn test_classify_submission_error_replacement_underpriced() {
        assert_eq!(
            DefaultEvmTransaction::classify_submission_error(
                &"replacement transaction underpriced"
            ),
            SubmissionErrorKind::ReplacementUnderpriced
        );
    }

    #[test]
    fn test_classify_submission_error_other() {
        assert!(matches!(
            DefaultEvmTransaction::classify_submission_error(&"execution reverted"),
            SubmissionErrorKind::Other(_)
        ));
        assert!(matches!(
            DefaultEvmTransaction::classify_submission_error(&"gas too low"),
            SubmissionErrorKind::Other(_)
        ));
        // insufficient funds is not a nonce-related error — maps to Other
        assert!(matches!(
            DefaultEvmTransaction::classify_submission_error(
                &"insufficient funds for gas * price + value"
            ),
            SubmissionErrorKind::Other(_)
        ));
    }

    #[test]
    fn test_classify_submission_error_nonce_too_high() {
        assert_eq!(
            DefaultEvmTransaction::classify_submission_error(&"nonce too high"),
            SubmissionErrorKind::NonceTooHigh
        );
        assert_eq!(
            DefaultEvmTransaction::classify_submission_error(&"exceeds next nonce"),
            SubmissionErrorKind::NonceTooHigh
        );
        assert_eq!(
            DefaultEvmTransaction::classify_submission_error(&"nonce too far in the future"),
            SubmissionErrorKind::NonceTooHigh
        );
        assert_eq!(
            DefaultEvmTransaction::classify_submission_error(&"nonce out of range"),
            SubmissionErrorKind::NonceTooHigh
        );
    }

    #[test]
    fn test_classify_submission_error_nonce_too_high_case_insensitive() {
        assert_eq!(
            DefaultEvmTransaction::classify_submission_error(&"Nonce Too High"),
            SubmissionErrorKind::NonceTooHigh
        );
        assert_eq!(
            DefaultEvmTransaction::classify_submission_error(&"NONCE OUT OF RANGE"),
            SubmissionErrorKind::NonceTooHigh
        );
        assert_eq!(
            DefaultEvmTransaction::classify_submission_error(&"Exceeds Next Nonce"),
            SubmissionErrorKind::NonceTooHigh
        );
    }

    /// Test submit_transaction with NonceTooLow on non-Sent (Submitted) tx
    /// Should return Ok and schedule nonce recovery status check
    #[tokio::test]
    async fn test_submit_transaction_nonce_too_low_on_submitted_schedules_recovery() {
        let mut mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mock_signer = MockSigner::new();
        let mut mock_job_producer = MockJobProducerTrait::new();
        let mock_price_calculator = MockPriceCalculator::new();
        let counter_service = MockTransactionCounterTrait::new();
        let mut mock_network = chain_id_mock_network();
        let network_model = create_test_network_repo_model("mainnet", Some(5));
        mock_network
            .expect_get_by_name()
            .with(eq(NetworkType::Evm), eq("mainnet"))
            .times(1)
            .return_once(move |_, _| Ok(Some(network_model)));
        let relayer = create_test_relayer();
        let mut test_tx = create_test_transaction();
        test_tx.status = TransactionStatus::Submitted;
        // Repriced after the last accepted send, so these bytes are unsent.
        test_tx.sent_at = Some((Utc::now() - chrono::Duration::seconds(60)).to_rfc3339());
        test_tx.priced_at = Some(Utc::now().to_rfc3339());
        test_tx.network_data = NetworkTransactionData::Evm(EvmTransactionData {
            nonce: Some(42),
            hash: Some("0xhash".to_string()),
            raw: Some(vec![1, 2, 3]),
            ..test_tx.network_data.get_evm_transaction_data().unwrap()
        });

        // Provider returns "nonce too low" error
        mock_provider
            .expect_send_raw_transaction()
            .times(1)
            .returning(|_| {
                Box::pin(async {
                    Err(crate::services::provider::ProviderError::Other(
                        "nonce too low".to_string(),
                    ))
                })
            });

        // Should persist status_reason
        let test_tx_clone = test_tx.clone();
        mock_transaction
            .expect_partial_update_if_version()
            .times(1)
            .withf(|_, _, update| update.status_reason.is_some())
            .returning(move |_, _, _| Ok(test_tx_clone.clone()));

        // Should schedule nonce recovery status check
        mock_job_producer
            .expect_produce_check_transaction_status_job()
            .times(1)
            .withf(|job, _| {
                job.status_check_retry_delay_seconds == 5
                    && job
                        .metadata
                        .as_ref()
                        .is_some_and(|m| m.contains_key(TX_NONCE_RECONCILE_TRIGGER))
            })
            .returning(|_, _| Box::pin(ready(Ok(()))));

        expect_release_write(&mut mock_transaction, &test_tx);

        let evm_transaction = EvmRelayerTransaction {
            relayer: relayer.clone(),
            provider: mock_provider,
            relayer_repository: Arc::new(mock_relayer),
            network_repository: Arc::new(mock_network),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(counter_service),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: mock_price_calculator,
            signer: mock_signer,
        };

        // Should return Ok (not error → Dead Queue)
        let result = evm_transaction.submit_transaction(test_tx).await;
        assert!(
            result.is_ok(),
            "Expected Ok on nonce error for non-Sent tx, got: {result:?}"
        );
    }

    /// Test submit_transaction with NonceTooLow on Sent tx schedules nonce recovery.
    /// NonceTooLow means the nonce was consumed, but we don't know by whom — could be
    /// our tx (retry after crash) or a different tx (multi-instance / external wallet).
    /// Must NOT blindly advance to Submitted; instead schedule reconciliation.
    #[tokio::test]
    async fn test_submit_transaction_nonce_too_low_on_sent_schedules_recovery() {
        let mut mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mock_signer = MockSigner::new();
        let mut mock_job_producer = MockJobProducerTrait::new();
        let mock_price_calculator = MockPriceCalculator::new();
        let counter_service = MockTransactionCounterTrait::new();
        let mut mock_network = chain_id_mock_network();
        let network_model = create_test_network_repo_model("mainnet", Some(5));
        mock_network
            .expect_get_by_name()
            .with(eq(NetworkType::Evm), eq("mainnet"))
            .times(1)
            .return_once(move |_, _| Ok(Some(network_model)));

        let relayer = create_test_relayer();
        let mut test_tx = create_test_transaction();
        test_tx.status = TransactionStatus::Sent;
        test_tx.sent_at = Some(Utc::now().to_rfc3339());
        test_tx.network_data = NetworkTransactionData::Evm(EvmTransactionData {
            nonce: Some(42),
            hash: Some("0xhash".to_string()),
            raw: Some(vec![1, 2, 3]),
            ..test_tx.network_data.get_evm_transaction_data().unwrap()
        });

        // Provider returns "nonce too low" error
        mock_provider
            .expect_send_raw_transaction()
            .times(1)
            .returning(|_| {
                Box::pin(async {
                    Err(crate::services::provider::ProviderError::Other(
                        "nonce too low".to_string(),
                    ))
                })
            });

        // Should persist status_reason (nonce recovery path)
        let test_tx_clone = test_tx.clone();
        mock_transaction
            .expect_partial_update_if_version()
            .times(1)
            .withf(|_, _, update| update.status_reason.is_some())
            .returning(move |_, _, _| Ok(test_tx_clone.clone()));

        // Should schedule nonce recovery status check
        mock_job_producer
            .expect_produce_check_transaction_status_job()
            .times(1)
            .withf(|job, _| {
                job.status_check_retry_delay_seconds == 5
                    && job
                        .metadata
                        .as_ref()
                        .is_some_and(|m| m.contains_key(TX_NONCE_RECONCILE_TRIGGER))
            })
            .returning(|_, _| Box::pin(ready(Ok(()))));

        expect_release_write(&mut mock_transaction, &test_tx);

        let evm_transaction = EvmRelayerTransaction {
            relayer: relayer.clone(),
            provider: mock_provider,
            relayer_repository: Arc::new(mock_relayer),
            network_repository: Arc::new(mock_network),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(counter_service),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: mock_price_calculator,
            signer: mock_signer,
        };

        // The nonce error returns Ok and keeps the release status.
        let result = evm_transaction.submit_transaction(test_tx.clone()).await;
        assert!(
            result.is_ok(),
            "Expected Ok on nonce too low for Sent tx, got: {result:?}"
        );
        // The release remains Submitted. Receipt checks resolve the nonce.
        let returned_tx = result.unwrap();
        assert_eq!(returned_tx.status, TransactionStatus::Submitted);
    }

    #[tokio::test]
    async fn test_submit_transaction_nonce_too_low_conflict_stops() {
        let mut mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mock_signer = MockSigner::new();
        let mut mock_job_producer = MockJobProducerTrait::new();
        let mock_price_calculator = MockPriceCalculator::new();
        let counter_service = MockTransactionCounterTrait::new();
        let mut mock_network = MockNetworkRepository::new();
        mock_network.expect_get_by_name().never();

        let relayer = create_test_relayer();
        let mut test_tx = create_test_transaction();
        test_tx.status = TransactionStatus::Sent;
        test_tx.sent_at = Some(Utc::now().to_rfc3339());
        test_tx.network_data = NetworkTransactionData::Evm(EvmTransactionData {
            nonce: Some(42),
            hash: Some("0xhash".to_string()),
            raw: Some(vec![1, 2, 3]),
            ..test_tx.network_data.get_evm_transaction_data().unwrap()
        });

        // Provider returns "nonce too low" error
        mock_provider
            .expect_send_raw_transaction()
            .times(1)
            .returning(|_| {
                Box::pin(async {
                    Err(crate::services::provider::ProviderError::Other(
                        "nonce too low".to_string(),
                    ))
                })
            });

        expect_release_write(&mut mock_transaction, &test_tx);
        // The guarded status_reason write loses to another writer
        let test_tx_clone = test_tx.clone();
        mock_transaction
            .expect_partial_update_if_version()
            .times(1)
            .withf(|_, _, update| update.status_reason.is_some())
            .returning(|id, _, _| {
                Err(crate::models::RepositoryError::ConcurrentUpdateConflict(id))
            });
        mock_transaction
            .expect_get_by_id_on_primary()
            .returning(move |_| Ok(test_tx_clone.clone()));

        // A stale job stops: no recovery job.
        mock_job_producer
            .expect_produce_check_transaction_status_job()
            .never();

        let evm_transaction = EvmRelayerTransaction {
            relayer: relayer.clone(),
            provider: mock_provider,
            relayer_repository: Arc::new(mock_relayer),
            network_repository: Arc::new(mock_network),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(counter_service),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: mock_price_calculator,
            signer: mock_signer,
        };

        let result = evm_transaction.submit_transaction(test_tx).await;
        assert!(result.unwrap_err().is_concurrent_update_conflict());
    }

    /// Test resubmit_transaction with NonceTooLow schedules recovery and treats as already submitted
    #[tokio::test]
    async fn test_resubmit_transaction_nonce_too_low_schedules_recovery() {
        let mut mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mut mock_signer = MockSigner::new();
        let mut mock_job_producer = MockJobProducerTrait::new();
        let mut mock_price_calculator = MockPriceCalculator::new();
        let counter_service = MockTransactionCounterTrait::new();
        let mut mock_network = chain_id_mock_network();
        let network_model = create_test_network_repo_model("mainnet", Some(5));
        mock_network
            .expect_get_by_name()
            .with(eq(NetworkType::Evm), eq("mainnet"))
            // Retry-delay lookup; "nonce too low" returns before the chain link.
            .times(1)
            .returning(move |_, _| Ok(Some(network_model.clone())));

        let relayer = create_test_relayer();
        let mut test_tx = create_test_transaction();
        test_tx.status = TransactionStatus::Submitted;
        test_tx.sent_at = Some(Utc::now().to_rfc3339());
        let original_hash = "0xoriginal_hash".to_string();
        test_tx.network_data = NetworkTransactionData::Evm(EvmTransactionData {
            nonce: Some(42),
            hash: Some(original_hash.clone()),
            raw: Some(vec![1, 2, 3]),
            ..test_tx.network_data.get_evm_transaction_data().unwrap()
        });
        test_tx.hashes = vec![original_hash.clone()];

        // Price calculator returns bumped price
        mock_price_calculator
            .expect_calculate_bumped_gas_price()
            .times(1)
            .returning(|_, _, _| {
                Ok(PriceParams {
                    gas_price: Some(25000000000),
                    max_fee_per_gas: None,
                    max_priority_fee_per_gas: None,
                    is_min_bumped: Some(true),
                    extra_fee: None,
                    total_cost: U256::from(525000000000000u64),
                })
            });

        // Balance check passes
        mock_provider
            .expect_get_balance()
            .times(1)
            .returning(|_| Box::pin(async { Ok(U256::from(1000000000000000000u64)) }));

        // Signer creates new transaction
        mock_signer
            .expect_sign_transaction()
            .times(1)
            .returning(|_| {
                Box::pin(ready(Ok(
                    crate::domain::relayer::SignTransactionResponse::Evm(
                        crate::domain::relayer::SignTransactionResponseEvm {
                            hash: "0xnew_hash".to_string(),
                            signature: crate::models::EvmTransactionDataSignature {
                                r: "r".to_string(),
                                s: "s".to_string(),
                                v: 1,
                                sig: "0xsignature".to_string(),
                            },
                            raw: vec![4, 5, 6],
                        },
                    ),
                )))
            });

        // Provider returns "nonce too low"
        mock_provider
            .expect_send_raw_transaction()
            .times(1)
            .returning(|_| {
                Box::pin(async {
                    Err(crate::services::provider::ProviderError::Other(
                        "nonce too low".to_string(),
                    ))
                })
            });

        // Should schedule nonce recovery status check
        mock_job_producer
            .expect_produce_check_transaction_status_job()
            .times(1)
            .withf(|job, _| {
                job.status_check_retry_delay_seconds == 5
                    && job
                        .metadata
                        .as_ref()
                        .is_some_and(|m| m.contains_key(TX_NONCE_RECONCILE_TRIGGER))
            })
            .returning(|_, _| Box::pin(ready(Ok(()))));

        // The candidate is saved before the nonce error.
        test_tx.priced_at = Some((Utc::now() - chrono::Duration::hours(1)).to_rfc3339());
        test_tx.sent_at = test_tx.priced_at.clone();
        expect_lifecycle_updates(&mut mock_transaction, &test_tx, 1);

        mock_network.expect_get_by_chain_id().returning(|_, _| {
            Ok(Some(
                super::super::status::tests::create_test_network_model(),
            ))
        });

        let evm_transaction = EvmRelayerTransaction {
            relayer: relayer.clone(),
            provider: mock_provider,
            relayer_repository: Arc::new(mock_relayer),
            network_repository: Arc::new(mock_network),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(counter_service),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: mock_price_calculator,
            signer: mock_signer,
        };

        let result = evm_transaction.resubmit_transaction(test_tx.clone()).await;
        assert!(result.is_ok());
        let updated_tx = result.unwrap();
        // The saved candidate remains current.
        if let NetworkTransactionData::Evm(evm_data) = &updated_tx.network_data {
            assert_eq!(evm_data.hash, Some("0xnew_hash".to_string()));
        } else {
            panic!("Expected EVM network data");
        }
    }

    /// Test submit_transaction with NonceTooHigh increments the retry counter in metadata
    #[tokio::test]
    async fn test_submit_transaction_nonce_too_high_increments_retry_counter() {
        let mut mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mock_signer = MockSigner::new();
        let mock_job_producer = MockJobProducerTrait::new();
        let mock_price_calculator = MockPriceCalculator::new();
        let counter_service = MockTransactionCounterTrait::new();
        let mock_network = default_mock_network();

        let relayer = create_test_relayer();
        let mut test_tx = create_test_transaction();
        test_tx.status = TransactionStatus::Sent;
        test_tx.sent_at = Some(Utc::now().to_rfc3339());
        test_tx.network_data = NetworkTransactionData::Evm(EvmTransactionData {
            nonce: Some(10),
            hash: Some("0xhash".to_string()),
            raw: Some(vec![1, 2, 3]),
            ..test_tx.network_data.get_evm_transaction_data().unwrap()
        });
        // Start with nonce_too_high_retries = 0 (below threshold of 3)
        test_tx.metadata = Some(crate::models::TransactionMetadata {
            nonce_too_high_retries: 0,
            ..Default::default()
        });

        // Provider returns "nonce too high" error
        mock_provider
            .expect_send_raw_transaction()
            .times(1)
            .returning(|_| {
                Box::pin(async {
                    Err(crate::services::provider::ProviderError::Other(
                        "nonce too high".to_string(),
                    ))
                })
            });

        expect_release_write(&mut mock_transaction, &test_tx);

        // Should persist incremented counter (nonce_too_high_retries = 1) in metadata
        let test_tx_clone = test_tx.clone();
        mock_transaction
            .expect_partial_update_if_version()
            .times(1)
            .withf(|_, _, update| {
                update
                    .metadata
                    .as_ref()
                    .map(|m| m.nonce_too_high_retries == 1)
                    .unwrap_or(false)
            })
            .returning(move |_, _, _| Ok(test_tx_clone.clone()));

        let evm_transaction = EvmRelayerTransaction {
            relayer: relayer.clone(),
            provider: mock_provider,
            relayer_repository: Arc::new(mock_relayer),
            network_repository: Arc::new(mock_network),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(counter_service),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: mock_price_calculator,
            signer: mock_signer,
        };

        // Should return Ok (not error → Dead Queue)
        let result = evm_transaction.submit_transaction(test_tx).await;
        assert!(
            result.is_ok(),
            "Expected Ok on nonce too high, got: {result:?}"
        );
    }

    /// Test submit_transaction with NonceTooHigh schedules health check job at threshold
    /// When nonce_too_high_retries reaches MAX_NONCE_TOO_HIGH_RETRIES (3), a health job is produced
    #[tokio::test]
    async fn test_submit_transaction_nonce_too_high_schedules_health_job_at_threshold() {
        let mut mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mock_signer = MockSigner::new();
        let mut mock_job_producer = MockJobProducerTrait::new();
        let mock_price_calculator = MockPriceCalculator::new();
        let counter_service = MockTransactionCounterTrait::new();
        let mock_network = default_mock_network();

        let relayer = create_test_relayer();
        let mut test_tx = create_test_transaction();
        test_tx.status = TransactionStatus::Sent;
        test_tx.sent_at = Some(Utc::now().to_rfc3339());
        test_tx.network_data = NetworkTransactionData::Evm(EvmTransactionData {
            nonce: Some(10),
            hash: Some("0xhash".to_string()),
            raw: Some(vec![1, 2, 3]),
            ..test_tx.network_data.get_evm_transaction_data().unwrap()
        });
        // Set retries to 2 so that after increment it becomes 3 = MAX_NONCE_TOO_HIGH_RETRIES
        test_tx.metadata = Some(crate::models::TransactionMetadata {
            nonce_too_high_retries: 2,
            ..Default::default()
        });

        // Provider returns "nonce too high" error
        mock_provider
            .expect_send_raw_transaction()
            .times(1)
            .returning(|_| {
                Box::pin(async {
                    Err(crate::services::provider::ProviderError::Other(
                        "nonce too high".to_string(),
                    ))
                })
            });

        expect_release_write(&mut mock_transaction, &test_tx);

        // Should persist incremented counter (nonce_too_high_retries = 3) in metadata
        let test_tx_clone = test_tx.clone();
        mock_transaction
            .expect_partial_update_if_version()
            .times(1)
            .withf(|_, _, update| {
                update
                    .metadata
                    .as_ref()
                    .map(|m| m.nonce_too_high_retries == 3)
                    .unwrap_or(false)
            })
            .returning(move |_, _, _| Ok(test_tx_clone.clone()));

        // Should schedule a relayer health check job at the threshold
        mock_job_producer
            .expect_produce_relayer_health_check_job()
            .times(1)
            .returning(|_, _| Box::pin(ready(Ok(()))));

        let evm_transaction = EvmRelayerTransaction {
            relayer: relayer.clone(),
            provider: mock_provider,
            relayer_repository: Arc::new(mock_relayer),
            network_repository: Arc::new(mock_network),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(counter_service),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: mock_price_calculator,
            signer: mock_signer,
        };

        // Should return Ok (not error → Dead Queue)
        let result = evm_transaction.submit_transaction(test_tx).await;
        assert!(
            result.is_ok(),
            "Expected Ok on nonce too high at threshold, got: {result:?}"
        );
    }

    /// Test resubmit_transaction with NonceTooHigh returns Ok without changing status
    #[tokio::test]
    async fn test_resubmit_transaction_nonce_too_high_returns_ok() {
        let mut mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mut mock_signer = MockSigner::new();
        let mock_job_producer = MockJobProducerTrait::new();
        let mut mock_price_calculator = MockPriceCalculator::new();
        let counter_service = MockTransactionCounterTrait::new();
        let mut mock_network = default_mock_network();

        let relayer = create_test_relayer();
        let mut test_tx = create_test_transaction();
        test_tx.status = TransactionStatus::Submitted;
        test_tx.sent_at = Some(Utc::now().to_rfc3339());
        let original_hash = "0xoriginal_hash".to_string();
        test_tx.network_data = NetworkTransactionData::Evm(EvmTransactionData {
            nonce: Some(10),
            hash: Some(original_hash.clone()),
            raw: Some(vec![1, 2, 3]),
            ..test_tx.network_data.get_evm_transaction_data().unwrap()
        });
        test_tx.hashes = vec![original_hash.clone()];
        // Start with nonce_too_high_retries = 0 (below threshold)
        test_tx.metadata = Some(crate::models::TransactionMetadata {
            nonce_too_high_retries: 0,
            ..Default::default()
        });

        // Price calculator returns bumped price
        mock_price_calculator
            .expect_calculate_bumped_gas_price()
            .times(1)
            .returning(|_, _, _| {
                Ok(PriceParams {
                    gas_price: Some(25000000000),
                    max_fee_per_gas: None,
                    max_priority_fee_per_gas: None,
                    is_min_bumped: Some(true),
                    extra_fee: None,
                    total_cost: U256::from(525000000000000u64),
                })
            });

        // Balance check passes
        mock_provider
            .expect_get_balance()
            .times(1)
            .returning(|_| Box::pin(async { Ok(U256::from(1000000000000000000u64)) }));

        // Signer creates new signed transaction
        mock_signer
            .expect_sign_transaction()
            .times(1)
            .returning(|_| {
                Box::pin(ready(Ok(
                    crate::domain::relayer::SignTransactionResponse::Evm(
                        crate::domain::relayer::SignTransactionResponseEvm {
                            hash: "0xnew_hash".to_string(),
                            signature: crate::models::EvmTransactionDataSignature {
                                r: "r".to_string(),
                                s: "s".to_string(),
                                v: 1,
                                sig: "0xsignature".to_string(),
                            },
                            raw: vec![4, 5, 6],
                        },
                    ),
                )))
            });

        // Provider returns "nonce too high" error on send
        mock_provider
            .expect_send_raw_transaction()
            .times(1)
            .returning(|_| {
                Box::pin(async {
                    Err(crate::services::provider::ProviderError::Other(
                        "nonce too high".to_string(),
                    ))
                })
            });

        let released = test_tx.clone();
        mock_transaction
            .expect_partial_update_if_version()
            .times(1)
            .withf(|_, _, update| update.hashes.is_some())
            .returning(move |_, _, update| {
                let mut tx = released.clone();
                tx.version += 1;
                tx.apply_partial_update(update);
                Ok(tx)
            });
        // Should persist incremented counter (nonce_too_high_retries = 1) in metadata
        let test_tx_clone = test_tx.clone();
        mock_transaction
            .expect_partial_update_if_version()
            .times(1)
            .withf(|_, _, update| {
                update
                    .metadata
                    .as_ref()
                    .map(|m| m.nonce_too_high_retries == 1)
                    .unwrap_or(false)
            })
            .returning(move |_, _, _| Ok(test_tx_clone.clone()));

        test_tx.priced_at = Some((Utc::now() - chrono::Duration::hours(1)).to_rfc3339());
        test_tx.sent_at = test_tx.priced_at.clone();
        mock_network.expect_get_by_chain_id().returning(|_, _| {
            Ok(Some(
                super::super::status::tests::create_test_network_model(),
            ))
        });

        let evm_transaction = EvmRelayerTransaction {
            relayer: relayer.clone(),
            provider: mock_provider,
            relayer_repository: Arc::new(mock_relayer),
            network_repository: Arc::new(mock_network),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(counter_service),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: mock_price_calculator,
            signer: mock_signer,
        };

        // Should return Ok without changing tx status
        let result = evm_transaction.resubmit_transaction(test_tx.clone()).await;
        assert!(
            result.is_ok(),
            "Expected Ok on nonce too high during resubmit, got: {result:?}"
        );
        let returned_tx = result.unwrap();
        // Status should remain Submitted (unchanged)
        assert_eq!(returned_tx.status, TransactionStatus::Submitted);
    }

    /// Helper: a Sent test transaction with nonce 42 and raw bytes, ready to submit.
    fn create_arbitrum_submit_tx() -> TransactionRepoModel {
        let mut test_tx = create_test_transaction();
        test_tx.status = TransactionStatus::Sent;
        test_tx.network_data = NetworkTransactionData::Evm(EvmTransactionData {
            nonce: Some(42),
            hash: Some("0xhash".to_string()),
            raw: Some(vec![1, 2, 3]),
            ..test_tx.network_data.get_evm_transaction_data().unwrap()
        });
        test_tx
    }

    /// Arbitrum: cancelling a Sent tx persists the NOOP but defers its resubmit while
    /// the nonce is above the chain head; at the head it is resubmitted.
    #[tokio::test]
    async fn test_cancel_arbitrum_sent_noop_resubmits_only_at_head() {
        for (on_chain_nonce, expect_job) in [(40u64, false), (42u64, true)] {
            let mut test_tx = create_arbitrum_submit_tx();
            test_tx.sent_at = None;

            let mut mock_provider = MockEvmProviderTrait::new();
            mock_provider
                .expect_get_transaction_count()
                .times(1)
                .returning(move |_| Box::pin(async move { Ok(on_chain_nonce) }));

            let mut mock_transaction = MockTransactionRepository::new();
            mock_transaction
                .expect_get_nonce_occupancy()
                .returning(|_, from, to| {
                    Ok((from..to)
                        .map(|n| (n, Some(TransactionStatus::Sent)))
                        .collect())
                });
            let test_tx_clone = test_tx.clone();
            mock_transaction
                .expect_partial_update_if_version()
                .times(1)
                .returning(move |_, _, update| {
                    let mut updated_tx = test_tx_clone.clone();
                    updated_tx.network_data =
                        update.network_data.unwrap_or(updated_tx.network_data);
                    updated_tx.is_canceled = update.is_canceled.or(updated_tx.is_canceled);
                    updated_tx.noop_count = update.noop_count;
                    Ok(updated_tx)
                });

            let mut mock_job_producer = MockJobProducerTrait::new();
            mock_job_producer
                .expect_produce_submit_transaction_job()
                .times(usize::from(expect_job))
                .returning(|_, _| Box::pin(ready(Ok(()))));
            mock_job_producer
                .expect_produce_send_notification_job()
                .returning(|_, _| Box::pin(ready(Ok(()))));

            let evm_transaction = EvmRelayerTransaction {
                relayer: create_test_relayer(),
                provider: mock_provider,
                relayer_repository: Arc::new(MockRelayerRepository::new()),
                network_repository: Arc::new(arbitrum_mock_network()),
                transaction_repository: Arc::new(mock_transaction),
                transaction_counter_service: Arc::new(MockTransactionCounterTrait::new()),
                job_producer: Arc::new(mock_job_producer),
                price_calculator: MockPriceCalculator::new(),
                signer: MockSigner::new(),
            };

            let cancelled = evm_transaction.cancel_transaction(test_tx).await.unwrap();
            assert_eq!(cancelled.status, TransactionStatus::Sent);
            assert_eq!(cancelled.is_canceled, Some(true));
            assert!(
                cancelled.noop_count.unwrap_or(0) > 0,
                "NOOP must be persisted"
            );
        }
    }

    /// Runs a successful Arbitrum submit at nonce 42 with `next_record` stored at
    /// nonce 43, and returns the delivery jobs produced for the successor.
    async fn run_arbitrum_chain_link(
        next_record: Option<TransactionRepoModel>,
    ) -> Vec<crate::jobs::TransactionCommand> {
        use std::sync::Mutex;

        let mut mock_transaction = MockTransactionRepository::new();
        let mock_relayer = MockRelayerRepository::new();
        let mut mock_provider = MockEvmProviderTrait::new();
        let mock_signer = MockSigner::new();
        let mut mock_job_producer = MockJobProducerTrait::new();
        let mock_price_calculator = MockPriceCalculator::new();
        let mut counter_service = MockTransactionCounterTrait::new();
        let mock_network = arbitrum_mock_network();

        let relayer = create_test_relayer();
        let test_tx = create_arbitrum_submit_tx();

        mock_provider
            .expect_send_raw_transaction()
            .times(1)
            .returning(|_| Box::pin(async { Ok("0xhash".to_string()) }));

        // The release write, then the accepted-send write.
        expect_lifecycle_updates(&mut mock_transaction, &test_tx, 2);

        // Successors are allocated up to nonce 49.
        counter_service
            .expect_get()
            .returning(|_, _| Box::pin(ready(Ok(Some(50)))));

        mock_transaction
            .expect_find_by_nonce()
            .times(1)
            .withf(|relayer_id, nonce| relayer_id == "test-relayer-id" && *nonce == 43)
            .returning(move |_, _| Ok(next_record.clone()));

        let jobs = Arc::new(Mutex::new(Vec::new()));
        let jobs_clone = jobs.clone();
        mock_job_producer
            .expect_produce_submit_transaction_job()
            .withf(|job, _| job.transaction_id == "next-tx-id")
            .returning(move |job, _| {
                jobs_clone.lock().unwrap().push(job.command.clone());
                Box::pin(ready(Ok(())))
            });
        mock_job_producer
            .expect_produce_send_notification_job()
            .returning(|_, _| Box::pin(ready(Ok(()))));

        let evm_transaction = EvmRelayerTransaction {
            relayer: relayer.clone(),
            provider: mock_provider,
            relayer_repository: Arc::new(mock_relayer),
            network_repository: Arc::new(mock_network),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(counter_service),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: mock_price_calculator,
            signer: mock_signer,
        };

        let result = evm_transaction.submit_transaction(test_tx).await;
        assert!(result.is_ok(), "Expected Ok, got: {result:?}");
        let jobs = jobs.lock().unwrap().clone();
        jobs
    }

    /// A never-broadcast Sent successor at nonce 43, created and priced `age_secs` ago.
    fn arbitrum_successor(age_secs: i64, nonce_too_high_retries: u32) -> TransactionRepoModel {
        let mut next_tx = create_arbitrum_submit_tx();
        next_tx.id = "next-tx-id".to_string();
        next_tx.sent_at = None;
        next_tx.created_at = (Utc::now() - chrono::Duration::seconds(age_secs)).to_rfc3339();
        next_tx.priced_at = Some(next_tx.created_at.clone());
        next_tx.metadata = Some(TransactionMetadata {
            nonce_too_high_retries,
            ..Default::default()
        });
        next_tx.network_data = NetworkTransactionData::Evm(EvmTransactionData {
            nonce: Some(43),
            ..next_tx.network_data.get_evm_transaction_data().unwrap()
        });
        next_tx
    }

    /// Arbitrum chain link: broadcast success at nonce N enqueues a submit job for a
    /// stuck, never-broadcast Sent tx at N+1. Stuck means a recorded nonce-too-high,
    /// or older than the resubmit age floor (a send that failed on a transport error).
    #[tokio::test]
    async fn test_submit_arbitrum_chain_link_enqueues_next_nonce() {
        use crate::jobs::TransactionCommand;

        for next_tx in [arbitrum_successor(1, 1), arbitrum_successor(60, 0)] {
            let jobs = run_arbitrum_chain_link(Some(next_tx)).await;
            assert_eq!(jobs.len(), 1);
            assert!(matches!(jobs[0], TransactionCommand::Submit));
        }
    }

    /// Arbitrum chain link: a successor released to `Submitted` for a send that failed
    /// (save-before-send, #1006) has bytes no node accepted; the link delivers it.
    #[tokio::test]
    async fn test_submit_arbitrum_chain_link_delivers_released_submitted() {
        use crate::jobs::TransactionCommand;

        let earlier = (Utc::now() - chrono::Duration::minutes(2)).to_rfc3339();
        for (case, sent_at) in [("never accepted", None), ("repriced", Some(earlier))] {
            let mut next_tx = arbitrum_successor(60, 0);
            next_tx.status = TransactionStatus::Submitted;
            next_tx.sent_at = sent_at;
            let jobs = run_arbitrum_chain_link(Some(next_tx)).await;
            assert_eq!(jobs.len(), 1, "{case}");
            assert!(matches!(jobs[0], TransactionCommand::Submit), "{case}");
        }
    }

    /// A `Submitted` successor whose current bytes a node accepted is not linked.
    #[tokio::test]
    async fn test_submit_arbitrum_chain_link_skips_accepted_submitted() {
        let mut next_tx = arbitrum_successor(60, 1);
        next_tx.status = TransactionStatus::Submitted;
        next_tx.sent_at = Some(Utc::now().to_rfc3339());
        assert!(run_arbitrum_chain_link(Some(next_tx)).await.is_empty());
    }

    /// Arbitrum chain link: a NOOP successor gets a resubmit job, which signs it.
    #[tokio::test]
    async fn test_submit_arbitrum_chain_link_resubmits_noop_successor() {
        use crate::jobs::TransactionCommand;

        let mut next_tx = arbitrum_successor(60, 0);
        // Expired, as a status-driven NOOP is: the NOOP branch must not check expiry.
        next_tx.valid_until = Some((Utc::now() - chrono::Duration::seconds(5)).to_rfc3339());
        let mut data = next_tx.network_data.get_evm_transaction_data().unwrap();
        data.to = Some(data.from.clone());
        data.value = U256::from(0);
        data.data = Some("0x".to_string());
        data.speed = Some(Speed::Fast);
        assert!(is_noop(&data));
        next_tx.network_data = NetworkTransactionData::Evm(data);

        let jobs = run_arbitrum_chain_link(Some(next_tx)).await;
        assert_eq!(jobs.len(), 1);
        assert!(matches!(jobs[0], TransactionCommand::Resubmit));
    }

    /// No successor job when the successor is already sent, missing, may still have
    /// its own first submit queued, or has expired.
    #[tokio::test]
    async fn test_submit_arbitrum_chain_link_skips_ineligible_next() {
        let already_sent = {
            let mut next_tx = arbitrum_successor(60, 1);
            next_tx.sent_at = Some(Utc::now().to_rfc3339());
            next_tx
        };
        let fresh_no_evidence = arbitrum_successor(1, 0);
        // Waited in Pending, then signed just now: its own submit job may be queued.
        let slow_prepare = {
            let mut next_tx = arbitrum_successor(60, 0);
            next_tx.priced_at = Some((Utc::now() - chrono::Duration::seconds(1)).to_rfc3339());
            next_tx
        };
        let expired = {
            let mut next_tx = arbitrum_successor(60, 1);
            next_tx.valid_until = Some((Utc::now() - chrono::Duration::seconds(5)).to_rfc3339());
            next_tx
        };
        for (case, next_record) in [
            ("already sent", Some(already_sent)),
            ("missing", None),
            ("fresh, no stuck evidence", Some(fresh_no_evidence)),
            ("slow prepare, signed just now", Some(slow_prepare)),
            ("expired", Some(expired)),
        ] {
            let jobs = run_arbitrum_chain_link(next_record).await;
            assert!(
                jobs.is_empty(),
                "{case}: expected no successor job, got {jobs:?}"
            );
        }
    }

    /// The submit worker does not broadcast a never-broadcast tx that expired while
    /// its job was queued.
    #[tokio::test]
    async fn test_submit_skips_expired_sent() {
        let mut tx = create_arbitrum_submit_tx();
        tx.valid_until = Some((Utc::now() - chrono::Duration::seconds(5)).to_rfc3339());
        let status = tx.status.clone();
        assert_eq!(submit_expired(tx).await.status, status);
    }

    /// Released for a send that failed, then expired: no node accepted the bytes, so
    /// the worker leaves the tx to the status checker's NOOP like a never-sent one.
    #[tokio::test]
    async fn test_submit_skips_expired_unsent_submitted() {
        let earlier = (Utc::now() - chrono::Duration::minutes(2)).to_rfc3339();
        let later = (Utc::now() - chrono::Duration::minutes(1)).to_rfc3339();
        for (case, sent_at) in [("released", None), ("repriced", Some(earlier.clone()))] {
            let mut tx = create_arbitrum_submit_tx();
            tx.status = TransactionStatus::Submitted;
            tx.priced_at = Some(later.clone());
            tx.sent_at = sent_at;
            tx.valid_until = Some((Utc::now() - chrono::Duration::seconds(5)).to_rfc3339());
            let returned = submit_expired(tx).await;
            assert_eq!(returned.status, TransactionStatus::Submitted, "{case}");
        }
    }

    /// A resubmit job queued before `valid_until` and run after it must not send
    /// the stored bytes or a repriced copy; the status checker NOOPs the tx.
    #[tokio::test]
    async fn test_resubmit_skips_expired_transaction() {
        let earlier = (Utc::now() - chrono::Duration::minutes(10)).to_rfc3339();
        for (case, sent_at) in [("unsent", None), ("accepted", Some(earlier.clone()))] {
            let mut tx = create_arbitrum_submit_tx();
            tx.status = TransactionStatus::Submitted;
            tx.priced_at = Some(earlier.clone());
            tx.sent_at = sent_at;
            tx.valid_until = Some((Utc::now() - chrono::Duration::seconds(5)).to_rfc3339());

            let mut mock_provider = MockEvmProviderTrait::new();
            mock_provider.expect_send_raw_transaction().never();
            let mut mock_transaction = MockTransactionRepository::new();
            mock_transaction.expect_partial_update_if_version().never();
            let mut mock_signer = MockSigner::new();
            mock_signer.expect_sign_transaction().never();

            let evm_transaction = EvmRelayerTransaction {
                relayer: create_test_relayer(),
                provider: mock_provider,
                relayer_repository: Arc::new(MockRelayerRepository::new()),
                network_repository: Arc::new(default_mock_network()),
                transaction_repository: Arc::new(mock_transaction),
                transaction_counter_service: Arc::new(MockTransactionCounterTrait::new()),
                job_producer: Arc::new(MockJobProducerTrait::new()),
                price_calculator: MockPriceCalculator::new(),
                signer: mock_signer,
            };
            let returned = evm_transaction.resubmit_transaction(tx).await.unwrap();
            assert_eq!(returned.status, TransactionStatus::Submitted, "{case}");
        }
    }

    /// Submits `tx` expecting no send and no write.
    async fn submit_expired(tx: TransactionRepoModel) -> TransactionRepoModel {
        let mut mock_provider = MockEvmProviderTrait::new();
        mock_provider.expect_send_raw_transaction().never();
        let mut mock_transaction = MockTransactionRepository::new();
        mock_transaction.expect_partial_update_if_version().never();

        let evm_transaction = EvmRelayerTransaction {
            relayer: create_test_relayer(),
            provider: mock_provider,
            relayer_repository: Arc::new(MockRelayerRepository::new()),
            network_repository: Arc::new(default_mock_network()),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(MockTransactionCounterTrait::new()),
            job_producer: Arc::new(MockJobProducerTrait::new()),
            price_calculator: MockPriceCalculator::new(),
            signer: MockSigner::new(),
        };

        evm_transaction.submit_transaction(tx).await.unwrap()
    }

    /// A tx converted to a NOOP after its job was queued has no signed bytes
    /// (make_noop drops them): the worker sends nothing and does not fail.
    #[tokio::test]
    async fn test_submit_skips_unsigned_noop() {
        for status in [TransactionStatus::Sent, TransactionStatus::Submitted] {
            let mut tx = create_arbitrum_submit_tx();
            tx.status = status.clone();
            let mut data = tx.network_data.get_evm_transaction_data().unwrap();
            data.to = Some(data.from.clone());
            data.value = U256::from(0);
            data.data = Some("0x".to_string());
            data.speed = Some(Speed::Fast);
            data.raw = None;
            data.signature = None;
            assert!(is_noop(&data));
            tx.network_data = NetworkTransactionData::Evm(data);

            let mut mock_provider = MockEvmProviderTrait::new();
            mock_provider.expect_send_raw_transaction().never();
            let mut mock_transaction = MockTransactionRepository::new();
            mock_transaction.expect_partial_update_if_version().never();

            let evm_transaction = EvmRelayerTransaction {
                relayer: create_test_relayer(),
                provider: mock_provider,
                relayer_repository: Arc::new(MockRelayerRepository::new()),
                network_repository: Arc::new(default_mock_network()),
                transaction_repository: Arc::new(mock_transaction),
                transaction_counter_service: Arc::new(MockTransactionCounterTrait::new()),
                job_producer: Arc::new(MockJobProducerTrait::new()),
                price_calculator: MockPriceCalculator::new(),
                signer: MockSigner::new(),
            };

            let returned = evm_transaction.submit_transaction(tx).await.unwrap();
            assert_eq!(returned.status, status);
        }
    }

    /// A freshly signed NOOP (a nonce-health gap filler) is broadcast by its first
    /// submit, even with an expired `valid_until`: a NOOP is never skipped.
    #[tokio::test]
    async fn test_submit_broadcasts_sent_noop() {
        let mut tx = create_arbitrum_submit_tx();
        tx.valid_until = Some((Utc::now() - chrono::Duration::seconds(5)).to_rfc3339());
        let mut data = tx.network_data.get_evm_transaction_data().unwrap();
        data.from = "0x742d35Cc6634C0532925a3b844Bc454e4438f44e".to_string();
        data.to = Some(data.from.clone());
        data.value = U256::from(0);
        data.data = Some("0x".to_string());
        data.speed = Some(Speed::Fast);
        assert!(is_noop(&data));
        let noop_raw =
            crate::domain::transaction::evm::test_helpers::test_utils::signed_raw(&data, 0);
        data.raw = Some(noop_raw.clone());
        tx.network_data = NetworkTransactionData::Evm(data);

        let mut mock_provider = MockEvmProviderTrait::new();
        mock_provider
            .expect_send_raw_transaction()
            .times(1)
            .withf(move |raw| raw == noop_raw.as_slice())
            .returning(|_| Box::pin(async { Ok("0xhash".to_string()) }));
        let mut mock_transaction = MockTransactionRepository::new();
        expect_lifecycle_updates(&mut mock_transaction, &tx, 2);
        let mut mock_job_producer = MockJobProducerTrait::new();
        mock_job_producer
            .expect_produce_send_notification_job()
            .returning(|_, _| Box::pin(ready(Ok(()))));

        let evm_transaction = EvmRelayerTransaction {
            relayer: create_test_relayer(),
            provider: mock_provider,
            relayer_repository: Arc::new(MockRelayerRepository::new()),
            network_repository: Arc::new(default_mock_network()),
            transaction_repository: Arc::new(mock_transaction),
            transaction_counter_service: Arc::new(MockTransactionCounterTrait::new()),
            job_producer: Arc::new(mock_job_producer),
            price_calculator: MockPriceCalculator::new(),
            signer: MockSigner::new(),
        };

        let returned = evm_transaction.submit_transaction(tx).await.unwrap();
        assert_eq!(returned.status, TransactionStatus::Submitted);
    }
}
