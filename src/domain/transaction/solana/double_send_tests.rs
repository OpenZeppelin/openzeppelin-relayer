//! A transaction must execute at most once, whatever the RPC node replies.
//!
//! Each blockhash gives the transaction a new signature, so the network does not see a
//! resubmission as a duplicate. The tests run the submit, resubmit and status jobs against
//! an in-memory repository and a fake chain that records every transaction that lands.
use super::SolanaRelayerTransaction;
use crate::{
    constants::{MAXIMUM_SOLANA_TX_ATTEMPTS, SOLANA_SENT_TIMEOUT_MINUTES},
    domain::transaction::Transaction as _,
    jobs::{MockJobProducerTrait, TransactionCommand},
    models::{
        EncodedSerializedTransaction, NetworkTransactionData, SolanaTransactionData,
        SolanaTransactionStatus, TransactionError, TransactionRepoModel, TransactionStatus,
        TransactionUpdateRequest,
    },
    repositories::{
        InMemoryTransactionRepository, MockRelayerRepository, Repository, TransactionRepository,
    },
    services::{
        provider::{MockSolanaProviderTrait, SolanaProviderError},
        signer::MockSolanaSignTrait,
    },
    utils::mocks::mockutils::{create_mock_solana_relayer, create_mock_solana_transaction},
};
use chrono::{Duration, Utc};
use solana_client::rpc_response::RpcSimulateTransactionResult;
use solana_sdk::{
    hash::Hash, message::Message, pubkey::Pubkey, signature::Signature,
    transaction::Transaction as SolanaTransaction,
};
use std::{
    str::FromStr,
    sync::{Arc, Mutex},
};

type Worker = SolanaRelayerTransaction<
    MockSolanaProviderTrait,
    MockRelayerRepository,
    InMemoryTransactionRepository,
    MockJobProducerTrait,
    MockSolanaSignTrait,
>;

#[derive(Default)]
struct Chain {
    valid_blockhashes: Vec<Hash>,
    landed: Vec<Signature>,
    /// The node accepts the transaction, but its reply does not reach the relayer.
    lose_replies: bool,
    /// The node drops the transaction without an error.
    drop_transactions: bool,
    lookups_fail: bool,
    /// Lands after the next query, in the last block that accepts its blockhash.
    lands_after_query: Option<Signature>,
    jobs: Vec<TransactionCommand>,
}

impl Chain {
    fn finish_query(&mut self) {
        if let Some(signature) = self.lands_after_query.take() {
            self.landed.push(signature);
            self.valid_blockhashes.clear();
        }
    }
}

struct Harness {
    repo: Arc<InMemoryTransactionRepository>,
    chain: Arc<Mutex<Chain>>,
    worker: Worker,
}

impl Harness {
    async fn new(status: TransactionStatus) -> Self {
        let chain = Arc::new(Mutex::new(Chain::default()));
        let repo = Arc::new(InMemoryTransactionRepository::new());

        let blockhash = Hash::new_unique();
        chain.lock().unwrap().valid_blockhashes.push(blockhash);
        repo.create(transaction(status, blockhash)).await.unwrap();

        let worker = SolanaRelayerTransaction::new(
            create_mock_solana_relayer("test".to_string(), false),
            Arc::new(MockRelayerRepository::new()),
            Arc::new(provider(&chain)),
            repo.clone(),
            Arc::new(job_producer(&chain)),
            Arc::new(signer()),
        )
        .unwrap();

        Self {
            repo,
            chain,
            worker,
        }
    }

    async fn stored(&self) -> TransactionRepoModel {
        self.repo.get_by_id("test".to_string()).await.unwrap()
    }

    async fn signature(&self) -> Option<String> {
        let network_data = self.stored().await.network_data;
        network_data
            .get_solana_transaction_data()
            .unwrap()
            .signature
    }

    fn landed(&self) -> usize {
        self.chain.lock().unwrap().landed.len()
    }

    /// Let the blockhash of the last attempt expire.
    async fn expire_blockhash(&self) {
        self.chain.lock().unwrap().valid_blockhashes.clear();
        if self.stored().await.sent_at.is_some() {
            self.repo
                .set_sent_at("test".to_string(), two_minutes_ago())
                .await
                .unwrap();
        }
    }

    /// Run a status check and every resubmit job that it queues.
    async fn check_status(&self) -> Result<(), TransactionError> {
        self.worker
            .handle_transaction_status(self.stored().await, None)
            .await?;
        let jobs = std::mem::take(&mut self.chain.lock().unwrap().jobs);
        for job in jobs {
            assert!(matches!(job, TransactionCommand::Resubmit));
            let _ = self.worker.resubmit_transaction(self.stored().await).await;
        }
        Ok(())
    }
}

fn two_minutes_ago() -> String {
    (Utc::now() - Duration::minutes(2)).to_rfc3339()
}

fn transaction(status: TransactionStatus, blockhash: Hash) -> TransactionRepoModel {
    let payer = Pubkey::from_str("11111111111111111111111111111112").unwrap();
    let transfer =
        solana_system_interface::instruction::transfer(&payer, &Pubkey::new_unique(), 1000);
    let mut transaction = SolanaTransaction::new_unsigned(Message::new(&[transfer], Some(&payer)));
    transaction.message.recent_blockhash = blockhash;
    transaction.signatures = vec![Signature::new_unique()];
    let signature = transaction.signatures[0].to_string();

    let mut tx = create_mock_solana_transaction();
    tx.created_at = two_minutes_ago();
    tx.network_data = NetworkTransactionData::Solana(SolanaTransactionData {
        transaction: Some(
            EncodedSerializedTransaction::try_from(&transaction)
                .unwrap()
                .into_inner(),
        ),
        signature: (status != TransactionStatus::Pending).then(|| signature.clone()),
        ..Default::default()
    });
    if status == TransactionStatus::Submitted {
        tx.sent_at = Some(two_minutes_ago());
        tx.hashes = vec![signature];
    }
    tx.status = status;
    tx
}

fn provider(chain: &Arc<Mutex<Chain>>) -> MockSolanaProviderTrait {
    let mut provider = MockSolanaProviderTrait::new();

    let state = chain.clone();
    provider.expect_send_transaction().returning(move |tx| {
        let mut chain = state.lock().unwrap();
        let signature = tx.signatures[0];
        let result = if chain.landed.contains(&signature) {
            Err(SolanaProviderError::AlreadyProcessed(signature.to_string()))
        } else if !chain
            .valid_blockhashes
            .contains(&tx.message.recent_blockhash)
        {
            Err(SolanaProviderError::BlockhashNotFound("expired".into()))
        } else {
            if !chain.drop_transactions {
                chain.landed.push(signature);
            }
            if chain.lose_replies {
                Err(SolanaProviderError::NetworkError("timed out".into()))
            } else {
                Ok(signature)
            }
        };
        Box::pin(async { result })
    });

    let state = chain.clone();
    provider
        .expect_get_transaction_status()
        .returning(move |signature| {
            let mut chain = state.lock().unwrap();
            let result = if chain.lookups_fail {
                Err(SolanaProviderError::RpcError("rate limited".into()))
            } else if chain.landed.contains(signature) {
                Ok(SolanaTransactionStatus::Finalized)
            } else {
                Err(SolanaProviderError::SignatureNotFound(
                    signature.to_string(),
                ))
            };
            chain.finish_query();
            Box::pin(async { result })
        });

    let state = chain.clone();
    provider
        .expect_is_blockhash_valid()
        .returning(move |blockhash, _| {
            let mut chain = state.lock().unwrap();
            let valid = chain.valid_blockhashes.contains(blockhash);
            chain.finish_query();
            Box::pin(async move { Ok(valid) })
        });

    // Resubmit/status helpers use the slot-aware variants. The fake node always answers from the
    // same slot, so the lagging-node guard never trips in these scenarios.
    let state = chain.clone();
    provider
        .expect_is_blockhash_valid_with_slot()
        .returning(move |blockhash, _| {
            let mut chain = state.lock().unwrap();
            let valid = chain.valid_blockhashes.contains(blockhash);
            chain.finish_query();
            Box::pin(async move { Ok((valid, 1u64)) })
        });

    let state = chain.clone();
    provider
        .expect_get_signature_statuses_with_slot()
        .returning(move |signatures| {
            let mut chain = state.lock().unwrap();
            let result = if chain.lookups_fail {
                Err(SolanaProviderError::RpcError("rate limited".into()))
            } else {
                let statuses = signatures
                    .iter()
                    .map(|signature| {
                        if chain.landed.contains(signature) {
                            Some(SolanaTransactionStatus::Finalized)
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>();
                Ok((statuses, 1u64))
            };
            chain.finish_query();
            Box::pin(async move { result })
        });

    let state = chain.clone();
    provider.expect_get_latest_blockhash().returning(move || {
        let blockhash = Hash::new_unique();
        state.lock().unwrap().valid_blockhashes.push(blockhash);
        Box::pin(async move { Ok(blockhash) })
    });

    provider
        .expect_calculate_total_fee()
        .returning(|_| Box::pin(async { Ok(5000) }));
    provider
        .expect_get_balance()
        .returning(|_| Box::pin(async { Ok(1_000_000) }));
    provider.expect_simulate_transaction().returning(|_| {
        Box::pin(async {
            Ok(RpcSimulateTransactionResult {
                err: None,
                logs: None,
                accounts: None,
                units_consumed: None,
                return_data: None,
                fee: None,
                inner_instructions: None,
                loaded_accounts_data_size: None,
                replacement_blockhash: None,
                pre_balances: None,
                post_balances: None,
                pre_token_balances: None,
                post_token_balances: None,
                loaded_addresses: None,
            })
        })
    });
    provider
}

fn job_producer(chain: &Arc<Mutex<Chain>>) -> MockJobProducerTrait {
    let mut job_producer = MockJobProducerTrait::new();
    let state = chain.clone();
    job_producer
        .expect_produce_submit_transaction_job()
        .returning(move |job, _| {
            state.lock().unwrap().jobs.push(job.command);
            Box::pin(async { Ok(()) })
        });
    job_producer
}

fn signer() -> MockSolanaSignTrait {
    let mut signer = MockSolanaSignTrait::new();
    signer
        .expect_sign()
        .returning(|_| Box::pin(async { Ok(Signature::new_unique()) }));
    signer
}

#[tokio::test]
async fn test_submit_with_lost_reply_executes_once() {
    let harness = Harness::new(TransactionStatus::Sent).await;
    harness.chain.lock().unwrap().lose_replies = true;

    let result = harness
        .worker
        .submit_transaction(harness.stored().await)
        .await;
    assert!(result.is_err());
    assert_eq!(harness.landed(), 1);

    harness.expire_blockhash().await;
    harness.check_status().await.unwrap();

    assert_eq!(harness.landed(), 1);
    assert_eq!(harness.stored().await.status, TransactionStatus::Confirmed);
}

#[tokio::test]
async fn test_submit_of_processed_transaction_executes_once() {
    let harness = Harness::new(TransactionStatus::Sent).await;
    harness.chain.lock().unwrap().lose_replies = true;
    let _ = harness
        .worker
        .submit_transaction(harness.stored().await)
        .await;

    // The second attempt gets `AlreadyProcessed`
    harness
        .worker
        .submit_transaction(harness.stored().await)
        .await
        .unwrap();

    harness.expire_blockhash().await;
    harness.check_status().await.unwrap();

    assert_eq!(harness.landed(), 1);
    assert_eq!(harness.stored().await.status, TransactionStatus::Confirmed);
}

#[tokio::test]
async fn test_resubmit_with_lost_reply_executes_once() {
    let harness = Harness::new(TransactionStatus::Submitted).await;
    harness.chain.lock().unwrap().lose_replies = true;

    for _ in 0..3 {
        harness.expire_blockhash().await;
        harness.check_status().await.unwrap();
    }

    assert_eq!(harness.landed(), 1);
    let tx = harness.stored().await;
    assert_eq!(tx.status, TransactionStatus::Confirmed);
    assert_eq!(tx.hashes.len(), 2);
}

#[tokio::test]
async fn test_queued_resubmit_jobs_execute_once() {
    let harness = Harness::new(TransactionStatus::Submitted).await;
    harness.expire_blockhash().await;

    for _ in 0..3 {
        harness
            .worker
            .resubmit_transaction(harness.stored().await)
            .await
            .unwrap();
    }

    assert_eq!(harness.landed(), 1);
}

#[tokio::test]
async fn test_resubmit_loses_against_newer_version() {
    let harness = Harness::new(TransactionStatus::Submitted).await;
    harness.expire_blockhash().await;
    let stale = harness.stored().await;
    harness
        .repo
        .partial_update("test".to_string(), TransactionUpdateRequest::default())
        .await
        .unwrap();

    let result = harness.worker.resubmit_transaction(stale).await;

    assert!(result.unwrap_err().is_concurrent_update_conflict());
    assert_eq!(harness.landed(), 0);
}

#[tokio::test]
async fn test_failed_signature_lookup_does_not_resubmit() {
    let harness = Harness::new(TransactionStatus::Submitted).await;
    harness.expire_blockhash().await;
    harness.chain.lock().unwrap().lookups_fail = true;

    assert!(harness.check_status().await.is_err());
    assert!(harness
        .worker
        .resubmit_transaction(harness.stored().await)
        .await
        .is_err());
    assert_eq!(harness.landed(), 0);

    harness.chain.lock().unwrap().lookups_fail = false;
    harness.check_status().await.unwrap();
    assert_eq!(harness.landed(), 1);
}

#[tokio::test]
async fn test_dropped_transaction_is_resubmitted() {
    let harness = Harness::new(TransactionStatus::Sent).await;
    harness.chain.lock().unwrap().drop_transactions = true;
    harness
        .worker
        .submit_transaction(harness.stored().await)
        .await
        .unwrap();
    harness.expire_blockhash().await;
    harness.check_status().await.unwrap();
    assert_eq!(harness.landed(), 0);

    harness.chain.lock().unwrap().drop_transactions = false;
    harness.expire_blockhash().await;
    harness.check_status().await.unwrap();
    harness.check_status().await.unwrap();

    assert_eq!(harness.landed(), 1);
    assert_eq!(harness.stored().await.status, TransactionStatus::Confirmed);
}

#[tokio::test]
async fn test_last_attempt_is_not_failed_while_it_can_land() {
    let harness = Harness::new(TransactionStatus::Submitted).await;
    let mut tx = harness.stored().await;
    let earlier_attempts = MAXIMUM_SOLANA_TX_ATTEMPTS - 1;
    tx.hashes
        .resize_with(earlier_attempts, || Signature::new_unique().to_string());
    harness.repo.update(tx.id.clone(), tx).await.unwrap();
    harness.chain.lock().unwrap().drop_transactions = true;

    harness.expire_blockhash().await;
    harness.check_status().await.unwrap();
    harness.check_status().await.unwrap();

    let tx = harness.stored().await;
    assert_eq!(tx.hashes.len(), MAXIMUM_SOLANA_TX_ATTEMPTS);
    assert_eq!(tx.status, TransactionStatus::Submitted);

    // The network includes it later
    let signature = Signature::from_str(&harness.signature().await.unwrap()).unwrap();
    harness.chain.lock().unwrap().landed.push(signature);
    harness.check_status().await.unwrap();
    assert_eq!(harness.stored().await.status, TransactionStatus::Confirmed);
}

#[tokio::test]
async fn test_landed_transaction_is_not_failed_by_sent_timeout() {
    let harness = Harness::new(TransactionStatus::Sent).await;
    let mut tx = harness.stored().await;
    tx.created_at = (Utc::now() - Duration::minutes(SOLANA_SENT_TIMEOUT_MINUTES + 1)).to_rfc3339();
    harness.repo.update(tx.id.clone(), tx).await.unwrap();
    harness.chain.lock().unwrap().lose_replies = true;
    let _ = harness
        .worker
        .submit_transaction(harness.stored().await)
        .await;

    harness.check_status().await.unwrap();

    assert_eq!(harness.landed(), 1);
    assert_eq!(harness.stored().await.status, TransactionStatus::Confirmed);
}

#[tokio::test]
async fn test_transaction_that_lands_during_the_checks_is_not_failed() {
    let harness = Harness::new(TransactionStatus::Sent).await;
    let mut tx = harness.stored().await;
    tx.created_at = (Utc::now() - Duration::minutes(SOLANA_SENT_TIMEOUT_MINUTES + 1)).to_rfc3339();
    harness.repo.update(tx.id.clone(), tx).await.unwrap();
    let signature = Signature::from_str(&harness.signature().await.unwrap()).unwrap();
    harness.chain.lock().unwrap().lands_after_query = Some(signature);

    harness.check_status().await.unwrap();

    assert_eq!(harness.landed(), 1);
    assert_eq!(harness.stored().await.status, TransactionStatus::Confirmed);
}

#[tokio::test]
async fn test_only_one_prepare_job_queues_a_submission() {
    let harness = Harness::new(TransactionStatus::Pending).await;
    let pending = harness.stored().await;

    harness
        .worker
        .prepare_transaction(pending.clone())
        .await
        .unwrap();
    let signature = harness.signature().await;
    assert!(signature.is_some());
    let result = harness.worker.prepare_transaction(pending).await;

    assert!(result.unwrap_err().is_concurrent_update_conflict());
    assert_eq!(harness.chain.lock().unwrap().jobs.len(), 1);
    assert_eq!(harness.signature().await, signature);
}
