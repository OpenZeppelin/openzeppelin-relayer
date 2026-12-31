//! Tests use the in-memory version check and inject faults at write boundaries.
use super::super::test_helpers::test_utils::signed_raw;
use super::tests::{
    create_test_network_model, create_test_no_mempool_network_model, make_mock_receipt,
};
use crate::{
    domain::{
        transaction::{
            evm::{
                is_noop, is_unsent, too_many_attempts, EvmRelayerTransaction,
                MockPriceCalculatorTrait, PriceParams,
            },
            Transaction,
        },
        SignTransactionResponse, SignTransactionResponseEvm,
    },
    jobs::{MockJobProducerTrait, StatusCheckContext, TransactionCommand},
    models::{
        evm::Speed, EvmTransactionData, EvmTransactionDataSignature, EvmTransactionRequest,
        NetworkTransactionData, NetworkTransactionRequest, NetworkType, RelayerEvmPolicy,
        RelayerNetworkPolicy, RelayerRepoModel, RepositoryError, TransactionRepoModel,
        TransactionStatus, TransactionUpdateRequest, U256,
    },
    repositories::{
        InMemoryTransactionCounter, InMemoryTransactionRepository, MockNetworkRepository,
        MockRelayerRepository, MockTransactionRepository, Repository, TransactionRepository,
    },
    services::{
        provider::{MockEvmProviderTrait, ProviderError},
        signer::MockSigner,
    },
};
use chrono::{Duration, Utc};
use futures::executor::block_on;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

type Worker = EvmRelayerTransaction<
    MockEvmProviderTrait,
    MockRelayerRepository,
    MockNetworkRepository,
    MockTransactionRepository,
    MockJobProducerTrait,
    MockSigner,
    InMemoryTransactionCounter,
    MockPriceCalculatorTrait,
>;

#[derive(Default)]
struct Events {
    noop_estimate: Option<Result<u64, ProviderError>>,
    priced_limit: Option<u64>,
    base_fee: Option<u64>,
    signs: Vec<Vec<u8>>,
    sent: Vec<Vec<u8>>,
    jobs: Vec<TransactionCommand>,
    job_tx_ids: Vec<String>,
    /// Status jobs queued: (transaction id, job metadata).
    status_jobs: Vec<(String, Option<std::collections::HashMap<String, String>>)>,
    notifications: usize,
    fail_health: bool,
    last_health_hint: Option<String>,
    health: usize,
    error: Option<&'static str>,
    typed_error: Option<ProviderError>,
    fault: Option<(&'static str, bool)>,
    fail_enqueue: bool,
    same_signature: bool,
    receipt: bool,
    cancel_in_send: bool,
    cap_hit: bool,
    low_balance: bool,
    // With this fixture, price and balance are both in gas units at 1 wei/gas.
    gas_budget: Option<u64>,
    quoted_limits: Vec<u64>,
    receipt_error: bool,
    /// The on-chain nonce; 7 (the record's nonce, unused) when unset.
    chain_nonce: Option<u64>,
    /// When set, only this hash has a receipt.
    receipt_for: Option<&'static str>,
    /// The market price; `price()` when unset.
    market: Option<PriceParams>,
}

struct Harness {
    repo: Arc<InMemoryTransactionRepository>,
    events: Arc<Mutex<Events>>,
    counter: Arc<InMemoryTransactionCounter>,
    worker: Worker,
}

fn tx(status: TransactionStatus) -> TransactionRepoModel {
    TransactionRepoModel {
        id: "tx".into(),
        relayer_id: "relayer".into(),
        status,
        created_at: (Utc::now() - Duration::hours(2)).to_rfc3339(),
        priced_at: Some((Utc::now() - Duration::hours(1)).to_rfc3339()),
        network_type: NetworkType::Evm,
        network_data: NetworkTransactionData::Evm(EvmTransactionData {
            chain_id: 1,
            from: "0x0000000000000000000000000000000000000001".into(),
            to: Some("0x0000000000000000000000000000000000000002".into()),
            value: U256::from(1),
            data: Some("0x".into()),
            gas_limit: Some(21000),
            gas_price: Some(20_000_000_000),
            nonce: Some(7),
            hash: Some("A".into()),
            raw: Some(vec![0]),
            speed: Some(Speed::Fast),
            ..Default::default()
        }),
        hashes: vec!["A".into()],
        ..Default::default()
    }
}

fn price() -> PriceParams {
    PriceParams {
        gas_price: Some(30_000_000_000),
        max_fee_per_gas: None,
        max_priority_fee_per_gas: None,
        is_min_bumped: Some(true),
        extra_fee: None,
        total_cost: U256::from(1),
    }
}

impl Harness {
    async fn new(
        initial: TransactionRepoModel,
        rollup: bool,
        pause_sign: Option<(Arc<Notify>, Arc<Notify>)>,
    ) -> Self {
        Self::with_policy(initial, rollup, pause_sign, RelayerEvmPolicy::default()).await
    }
    async fn with_policy(
        initial: TransactionRepoModel,
        rollup: bool,
        pause_sign: Option<(Arc<Notify>, Arc<Notify>)>,
        policy: RelayerEvmPolicy,
    ) -> Self {
        let repo = Arc::new(InMemoryTransactionRepository::new());
        Self::with_pricing(initial, rollup, pause_sign, policy, None, repo).await
    }

    async fn with_pricing(
        initial: TransactionRepoModel,
        rollup: bool,
        pause_sign: Option<(Arc<Notify>, Arc<Notify>)>,
        policy: RelayerEvmPolicy,
        calculator: Option<MockPriceCalculatorTrait>,
        repo: Arc<InMemoryTransactionRepository>,
    ) -> Self {
        let relayer_id = initial.relayer_id.clone();
        repo.create(initial).await.unwrap();
        let counter = Arc::new(InMemoryTransactionCounter::new());
        let events = Arc::new(Mutex::new(Events::default()));
        let mut mock_repo = MockTransactionRepository::new();
        let r = repo.clone();
        let e = events.clone();
        mock_repo
            .expect_partial_update_if_version()
            .returning(move |id, version, update| {
                let kind = if update.is_canceled == Some(true) {
                    "cancel"
                } else if update.priced_at.is_some()
                    && update.hashes.is_none()
                    && update.network_data.is_some()
                {
                    "presign"
                } else if update.hashes.is_some() {
                    "save"
                } else if update.sent_at.is_some() {
                    "post"
                } else if update.status == Some(TransactionStatus::Submitted) {
                    "release"
                } else {
                    "other"
                };
                let fault = {
                    let mut events = e.lock().unwrap();
                    if events.fault.is_some_and(|(action, _)| action == kind) {
                        events.fault.take()
                    } else {
                        None
                    }
                };
                if let Some((_, lost_reply)) = fault {
                    if lost_reply {
                        block_on(r.partial_update_if_version(id.clone(), version, update))?;
                    }
                    if kind == "presign" {
                        return Err(RepositoryError::ConnectionError(
                            "presign interrupted".into(),
                        ));
                    }
                    return Err(RepositoryError::ConcurrentUpdateConflict(id));
                }
                block_on(r.partial_update_if_version(id, version, update))
            });
        let r = repo.clone();
        mock_repo
            .expect_partial_update()
            .returning(move |id, update| block_on(r.partial_update(id, update)));
        let r = repo.clone();
        mock_repo
            .expect_get_nonce_occupancy()
            .returning(move |relayer, from, to| block_on(r.get_nonce_occupancy(relayer, from, to)));
        let r = repo.clone();
        mock_repo
            .expect_get_by_id_on_primary()
            .returning(move |id| block_on(r.get_by_id_on_primary(id)));
        let r = repo.clone();
        mock_repo
            .expect_find_by_nonce()
            .returning(move |relayer, nonce| block_on(r.find_by_nonce(relayer, nonce)));
        let r = repo.clone();
        mock_repo
            .expect_find_by_nonce_on_primary()
            .returning(move |relayer, nonce| block_on(r.find_by_nonce_on_primary(relayer, nonce)));
        let mut provider = MockEvmProviderTrait::new();
        let e = events.clone();
        provider.expect_estimate_gas().returning(move |request| {
            assert_eq!(request.to.as_ref(), Some(&request.from));
            assert_eq!(request.value, U256::ZERO);
            assert_eq!(request.data.as_deref(), Some("0x"));
            assert!(request.gas_limit.is_none() && request.nonce.is_none());
            assert!(request.gas_price.is_none() && request.max_fee_per_gas.is_none());
            assert!(request.max_priority_fee_per_gas.is_none() && request.raw.is_none());
            let result = e
                .lock()
                .unwrap()
                .noop_estimate
                .take()
                .expect("unexpected gas estimate");
            Box::pin(async move { result })
        });
        let e = events.clone();
        provider.expect_get_balance().returning(move |_| {
            let events = e.lock().unwrap();
            let balance = if let Some(budget) = events.gas_budget {
                U256::from(budget)
            } else if events.low_balance {
                U256::ZERO
            } else {
                U256::from(10u128.pow(19))
            };
            Box::pin(async move { Ok(balance) })
        });
        let e = events.clone();
        provider.expect_get_block_by_number().returning(move || {
            let base_fee = e.lock().unwrap().base_fee.unwrap_or(1);
            Box::pin(async move {
                let mut b: alloy::rpc::types::Block = alloy::rpc::types::Block::default();
                b.header.gas_limit = 30_000_000;
                b.header.base_fee_per_gas = Some(base_fee);
                Ok(alloy::network::AnyRpcBlock::from(b))
            })
        });
        let e = events.clone();
        provider.expect_get_transaction_count().returning(move |_| {
            let nonce = e.lock().unwrap().chain_nonce.unwrap_or(7);
            Box::pin(async move { Ok(nonce) })
        });
        // The mined payload of a recovered hash is unreadable: recovery keeps
        // the stored fields.
        provider
            .expect_raw_request_dyn()
            .returning(|_, _| Box::pin(async { Err(ProviderError::Other("unavailable".into())) }));
        let e = events.clone();
        provider
            .expect_get_transaction_receipt()
            .returning(move |hash| {
                let (receipt, fail) = {
                    let events = e.lock().unwrap();
                    let receipt = match events.receipt_for {
                        Some(mined) => hash == mined,
                        None => events.receipt,
                    };
                    (receipt, events.receipt_error)
                };
                Box::pin(async move {
                    if fail {
                        return Err(ProviderError::Timeout);
                    }
                    Ok(receipt.then(|| make_mock_receipt(true, Some(100))))
                })
            });
        provider
            .expect_get_block_number()
            .returning(|| Box::pin(async { Ok(120) }));
        let r = repo.clone();
        let e = events.clone();
        provider
            .expect_send_raw_transaction()
            .returning(move |raw| {
                let r = r.clone();
                let e = e.clone();
                let raw = raw.to_vec();
                Box::pin(async move {
                    let stored = r.get_by_id("tx".into()).await.unwrap();
                    // These checks fail if either guarded write moves after the send.
                    assert_eq!(
                        stored.status,
                        TransactionStatus::Submitted,
                        "release must precede send"
                    );
                    let data = stored.network_data.get_evm_transaction_data().unwrap();
                    assert_eq!(data.raw.as_ref(), Some(&raw), "save must precede send");
                    assert!(stored.hashes.contains(data.hash.as_ref().unwrap()));
                    assert!(stored.priced_at.is_some());
                    let (error, typed_error, cancel) = {
                        let mut events = e.lock().unwrap();
                        events.sent.push(raw);
                        (
                            events.error,
                            events.typed_error.take(),
                            events.cancel_in_send,
                        )
                    };
                    if cancel {
                        let mut data = data;
                        data.raw = None;
                        data.signature = None;
                        data.to = Some(data.from.clone());
                        data.value = U256::from(0);
                        data.data = Some("0x".into());
                        r.partial_update_if_version(
                            stored.id,
                            stored.version,
                            TransactionUpdateRequest {
                                network_data: Some(NetworkTransactionData::Evm(data)),
                                is_canceled: Some(true),
                                ..Default::default()
                            },
                        )
                        .await
                        .unwrap();
                        e.lock().unwrap().cancel_in_send = false;
                    }
                    if let Some(error) = typed_error {
                        return Err(error);
                    }
                    match error {
                        Some(message) => Err(ProviderError::Other(message.into())),
                        None => Ok("hash".into()),
                    }
                })
            });
        let mut signer = MockSigner::new();
        let e = events.clone();
        signer.expect_sign_transaction().returning(move |data| {
            let (tag, raw) = {
                let mut events = e.lock().unwrap();
                let tag = if events.same_signature {
                    0
                } else {
                    (events.signs.len() + 1) as u8
                };
                // A NOOP's bytes are sent only if they decode to the NOOP.
                let data = data.get_evm_transaction_data().unwrap();
                let raw = if is_noop(&data) {
                    signed_raw(&data, tag.into())
                } else {
                    vec![tag]
                };
                events.signs.push(raw.clone());
                (tag, raw)
            };
            let pause = if tag == 1 { pause_sign.clone() } else { None };
            Box::pin(async move {
                if let Some((reached, release)) = pause {
                    reached.notify_one();
                    release.notified().await;
                }
                Ok(SignTransactionResponse::Evm(SignTransactionResponseEvm {
                    hash: if tag == 0 {
                        "A".into()
                    } else {
                        format!("H{tag}")
                    },
                    raw,
                    signature: EvmTransactionDataSignature {
                        r: "r".into(),
                        s: "s".into(),
                        v: 1,
                        sig: "sig".into(),
                    },
                }))
            })
        });
        let mut jobs = MockJobProducerTrait::new();
        let e = events.clone();
        jobs.expect_produce_submit_transaction_job()
            .returning(move |job, _| {
                let fail = {
                    let mut events = e.lock().unwrap();
                    if !events.fail_enqueue {
                        events.jobs.push(job.command);
                        events.job_tx_ids.push(job.transaction_id);
                    }
                    events.fail_enqueue
                };
                Box::pin(async move {
                    if fail {
                        Err(crate::jobs::JobProducerError::QueueError(
                            "enqueue failed".into(),
                        ))
                    } else {
                        Ok(())
                    }
                })
            });
        let e = events.clone();
        jobs.expect_produce_send_notification_job()
            .returning(move |_, _| {
                e.lock().unwrap().notifications += 1;
                Box::pin(async { Ok(()) })
            });
        let e = events.clone();
        jobs.expect_produce_relayer_health_check_job()
            .returning(move |job, _| {
                let mut events = e.lock().unwrap();
                if events.fail_health {
                    return Box::pin(async {
                        Err(crate::jobs::JobProducerError::QueueError(
                            "health unavailable".into(),
                        ))
                    });
                }
                events.health += 1;
                events.last_health_hint = job.metadata.and_then(|meta| {
                    meta.get(crate::constants::HEALTH_CHECK_NONCE_HINT_KEY)
                        .cloned()
                });
                Box::pin(async { Ok(()) })
            });
        let e = events.clone();
        jobs.expect_produce_check_transaction_status_job()
            .returning(move |job, _| {
                e.lock()
                    .unwrap()
                    .status_jobs
                    .push((job.transaction_id, job.metadata));
                Box::pin(async { Ok(()) })
            });
        let mut network = MockNetworkRepository::new();
        let model = move || {
            let mut model = if rollup {
                create_test_no_mempool_network_model()
            } else {
                create_test_network_model()
            };
            if rollup {
                if let crate::models::NetworkConfigData::Evm(ref mut config) = model.config {
                    config
                        .common
                        .tags
                        .as_mut()
                        .unwrap()
                        .push(crate::constants::ARBITRUM_BASED_TAG.into());
                }
            }
            model
        };
        network
            .expect_get_by_chain_id()
            .returning(move |_, _| Ok(Some(model())));
        network
            .expect_get_by_name()
            .returning(move |_, _| Ok(Some(model())));
        let mut calc = calculator.unwrap_or_else(MockPriceCalculatorTrait::new);
        let e = events.clone();
        calc.expect_calculate_bumped_gas_price()
            .returning(move |data, _, force| {
                if data.chain_id == 42161 && data.speed.is_some() {
                    assert!(!force);
                    assert!(data.gas_price.is_none() && data.max_fee_per_gas.is_none());
                }
                let mut events = e.lock().unwrap();
                events.priced_limit = data.gas_limit;
                if events.gas_budget.is_some() {
                    let limit = data.gas_limit.unwrap();
                    events.quoted_limits.push(limit);
                    return Box::pin(async move {
                        Ok(PriceParams {
                            gas_price: Some(1),
                            total_cost: U256::from(limit),
                            ..price()
                        })
                    });
                }
                let cap_hit = events.cap_hit;
                Box::pin(async move {
                    Ok(PriceParams {
                        is_min_bumped: Some(!cap_hit),
                        ..price()
                    })
                })
            });
        let e = events.clone();
        calc.expect_get_transaction_price_params()
            .returning(move |_, _| {
                let market = e.lock().unwrap().market.clone().unwrap_or_else(price);
                Box::pin(async move { Ok(market) })
            });
        let worker = Worker::new(
            RelayerRepoModel {
                id: relayer_id,
                address: "0x0000000000000000000000000000000000000001".into(),
                network: "mainnet".into(),
                notification_id: Some("notification".into()),
                policies: RelayerNetworkPolicy::Evm(policy),
                ..Default::default()
            },
            provider,
            Arc::new(MockRelayerRepository::new()),
            Arc::new(network),
            Arc::new(mock_repo),
            counter.clone(),
            Arc::new(jobs),
            calc,
            signer,
        )
        .unwrap();
        Self {
            repo,
            events,
            counter,
            worker,
        }
    }
    async fn stored(&self) -> TransactionRepoModel {
        self.repo.get_by_id("tx".into()).await.unwrap()
    }
    async fn patch(&self, update: TransactionUpdateRequest) -> TransactionRepoModel {
        let t = self.stored().await;
        self.repo
            .partial_update_if_version(t.id, t.version, update)
            .await
            .unwrap()
    }
    async fn age_payload(&self, seconds: i64) {
        let before = self.stored().await;
        let old_price =
            chrono::DateTime::parse_from_rfc3339(before.priced_at.as_ref().unwrap()).unwrap();
        // Age the timer base while preserving the order of pricing and sending.
        let old_base = before.sent_at.as_ref().map_or(old_price, |time| {
            chrono::DateTime::parse_from_rfc3339(time)
                .unwrap()
                .max(old_price)
        });
        let shift = (Utc::now() - Duration::seconds(seconds)).signed_duration_since(old_base);
        let new_price = old_price + shift;
        let sent_at = before.sent_at.map(|time| {
            (chrono::DateTime::parse_from_rfc3339(&time).unwrap() + shift).to_rfc3339()
        });
        self.patch(TransactionUpdateRequest {
            priced_at: Some(new_price.to_rfc3339()),
            sent_at,
            ..Default::default()
        })
        .await;
    }
    async fn cycle(&self) {
        self.events.lock().unwrap().jobs.clear();
        self.worker
            .handle_transaction_status(self.stored().await, None)
            .await
            .unwrap();
    }
    async fn run_job(&self, job: TransactionCommand) {
        let tx = self.stored().await;
        match job {
            TransactionCommand::Submit | TransactionCommand::Resend => {
                self.worker.submit_transaction(tx).await.unwrap();
            }
            TransactionCommand::Resubmit => {
                self.worker.resubmit_transaction(tx).await.unwrap();
            }
            _ => panic!("unexpected job"),
        }
    }
    // Item 14: cross both boundaries again, then check all persistent payload fields.
    async fn recover(&self, needs_sign: bool) {
        let before = self.stored().await;
        {
            let mut events = self.events.lock().unwrap();
            events.error = None;
            events.typed_error = None;
        }
        self.age_payload(30).await;
        let priced_at = self.stored().await.priced_at;
        self.cycle().await;
        let jobs = self.events.lock().unwrap().jobs.clone();
        assert_eq!(jobs.len(), 1);
        if needs_sign {
            assert!(matches!(jobs[0], TransactionCommand::Resubmit));
        }
        let signs = self.events.lock().unwrap().signs.len();
        self.run_job(jobs[0].clone()).await;
        assert_eq!(
            self.events.lock().unwrap().signs.len(),
            signs + usize::from(needs_sign)
        );
        let after = self.stored().await;
        let data = after.network_data.get_evm_transaction_data().unwrap();
        assert!(after.sent_at.is_some());
        assert!(after.priced_at.is_some());
        if !needs_sign {
            assert_eq!(after.priced_at, priced_at);
            assert_eq!(after.hashes, before.hashes);
            assert_eq!(
                data.raw,
                before.network_data.get_evm_transaction_data().unwrap().raw
            );
        }
        assert!(after.hashes.contains(data.hash.as_ref().unwrap()));
        assert_eq!(self.events.lock().unwrap().sent.last(), data.raw.as_ref());
    }
}

#[tokio::test]
async fn resubmit_saves_before_send_and_uses_returned_version() {
    let h = Harness::new(tx(TransactionStatus::Submitted), false, None).await;
    let result = h
        .worker
        .resubmit_transaction(h.stored().await)
        .await
        .unwrap();
    assert_eq!(result.hashes, ["A", "H1"]);
    assert!(result.sent_at.is_some());
    assert_eq!(result.version, 2);
    assert_eq!(result.metadata.unwrap().accepted_sends, 1);
}

#[tokio::test]
async fn submit_releases_sent_and_submitted_before_send() {
    for status in [TransactionStatus::Sent, TransactionStatus::Submitted] {
        let h = Harness::new(tx(status), false, None).await;
        let result = h.worker.submit_transaction(h.stored().await).await.unwrap();
        assert_eq!(result.version, 2);
        assert!(result.sent_at.is_some());
        assert!(h.events.lock().unwrap().signs.is_empty());
    }
}

#[tokio::test]
async fn save_conflict_sends_and_notifies_nothing_then_recovers() {
    let h = Harness::new(tx(TransactionStatus::Submitted), false, None).await;
    h.events.lock().unwrap().fault = Some(("save", false));
    assert!(h
        .worker
        .resubmit_transaction(h.stored().await)
        .await
        .unwrap_err()
        .is_concurrent_update_conflict());
    assert!(h.events.lock().unwrap().sent.is_empty());
    assert_eq!(h.events.lock().unwrap().notifications, 0);
    // The old bytes exist. The next cycle sends them without a new signature.
    h.recover(false).await;
}

#[tokio::test]
async fn failed_send_keeps_saved_hash_and_resends_without_signing() {
    let h = Harness::new(tx(TransactionStatus::Submitted), false, None).await;
    h.events.lock().unwrap().error = Some("transport error");
    assert!(h
        .worker
        .resubmit_transaction(h.stored().await)
        .await
        .is_err());
    let stored = h.stored().await;
    assert_eq!(stored.hashes, ["A", "H1"]);
    assert!(stored.sent_at.is_none());
    assert!(stored.priced_at.is_some());
    // A status cycle and a retried job before the price timer send the saved bytes.
    h.age_payload(30).await;
    h.cycle().await;
    assert!(matches!(
        h.events.lock().unwrap().jobs.as_slice(),
        [TransactionCommand::Submit]
    ));
    let before = h.stored().await;
    h.events.lock().unwrap().error = None;
    let same = h.worker.resubmit_transaction(before.clone()).await.unwrap();
    assert_eq!(same.priced_at, before.priced_at);
    assert_eq!(same.hashes, ["A", "H1"]);
    assert!(!is_unsent(&same).unwrap());
    assert_eq!(h.events.lock().unwrap().sent.last(), Some(&vec![1u8]));
    assert_eq!(h.events.lock().unwrap().signs.len(), 1);
}

#[tokio::test]
async fn duplicate_resubmit_jobs_sign_once_per_timer() {
    let h = Harness::new(tx(TransactionStatus::Submitted), false, None).await;
    h.worker
        .resubmit_transaction(h.stored().await)
        .await
        .unwrap();
    h.worker
        .resubmit_transaction(h.stored().await)
        .await
        .unwrap();
    assert_eq!(h.events.lock().unwrap().signs.len(), 1);
    assert_eq!(h.stored().await.hashes, ["A", "H1"]);
}

#[tokio::test]
async fn accepted_a_failed_b_uses_unsent_stamp_and_reprice_has_priority() {
    let h = Harness::new(tx(TransactionStatus::Submitted), false, None).await;
    h.worker.submit_transaction(h.stored().await).await.unwrap();
    h.age_payload(10000).await;
    h.events.lock().unwrap().error = Some("transport");
    assert!(h
        .worker
        .resubmit_transaction(h.stored().await)
        .await
        .is_err());
    assert!(is_unsent(&h.stored().await).unwrap());
    // B is unsent and its price timer is due: a reprice comes before a resend.
    h.age_payload(10000).await;
    h.cycle().await;
    assert!(matches!(
        h.events.lock().unwrap().jobs.as_slice(),
        [TransactionCommand::Resubmit]
    ));
    h.recover(false).await;
    // Both the resend age and price timer are due. Only a reprice is queued.
    h.age_payload(10000).await;
    h.cycle().await;
    assert!(matches!(
        h.events.lock().unwrap().jobs.as_slice(),
        [TransactionCommand::Resubmit]
    ));
    h.run_job(TransactionCommand::Resubmit).await;
}

#[tokio::test]
async fn no_raw_submit_is_a_noop_and_resubmit_signs_at_once() {
    let h = Harness::new(tx(TransactionStatus::Sent), false, None).await;
    let mut data = h
        .stored()
        .await
        .network_data
        .get_evm_transaction_data()
        .unwrap();
    data.raw = None;
    h.patch(TransactionUpdateRequest {
        network_data: Some(NetworkTransactionData::Evm(data)),
        priced_at: Some(Utc::now().to_rfc3339()),
        ..Default::default()
    })
    .await;
    h.worker.submit_transaction(h.stored().await).await.unwrap();
    assert!(h.events.lock().unwrap().sent.is_empty());
    h.cycle().await;
    assert!(matches!(
        h.events.lock().unwrap().jobs.as_slice(),
        [TransactionCommand::Resubmit]
    ));
    h.run_job(TransactionCommand::Resubmit).await;
    assert_eq!(h.events.lock().unwrap().signs.len(), 1);
}

#[tokio::test]
async fn cancel_failed_enqueue_and_lost_cancel_reply_recover_without_wait() {
    for lost_reply in [false, true] {
        let mut initial = tx(TransactionStatus::Sent);
        initial.created_at = Utc::now().to_rfc3339();
        let h = Harness::new(initial, false, None).await;
        h.events.lock().unwrap().fail_enqueue = !lost_reply;
        if lost_reply {
            h.events.lock().unwrap().fault = Some(("cancel", true));
        }
        let result = h.worker.cancel_transaction(h.stored().await).await;
        if lost_reply {
            assert!(result.unwrap_err().is_concurrent_update_conflict());
        }
        let t = h.stored().await;
        let d = t.network_data.get_evm_transaction_data().unwrap();
        assert!(is_noop(&d));
        assert!(d.raw.is_none());
        assert!(d.signature.is_none());
        assert_eq!(d.hash.as_deref(), Some("A"));
        h.events.lock().unwrap().fail_enqueue = false;
        h.cycle().await;
        assert!(matches!(
            h.events.lock().unwrap().jobs.as_slice(),
            [TransactionCommand::Resubmit]
        ));
        h.run_job(TransactionCommand::Resubmit).await;
        let events = h.events.lock().unwrap();
        assert_eq!(events.sent, [events.signs[0].clone()]);
        drop(events);
        assert_eq!(h.stored().await.hashes, ["A", "H1"]);
        assert!(h.stored().await.sent_at.is_some());
        assert!(h.stored().await.priced_at.is_some());
    }
}

#[tokio::test]
async fn stale_submit_after_clean_cancel_sends_only_noop() {
    let h = Harness::new(tx(TransactionStatus::Sent), false, None).await;
    let stale = h.stored().await;
    h.worker.cancel_transaction(stale.clone()).await.unwrap();
    assert!(h
        .worker
        .submit_transaction(stale)
        .await
        .unwrap_err()
        .is_concurrent_update_conflict());
    assert!(h.events.lock().unwrap().sent.is_empty());
    h.recover(true).await;
    for command in [
        TransactionCommand::Submit,
        TransactionCommand::Resend,
        TransactionCommand::Resubmit,
    ] {
        h.run_job(command).await;
    }
    let events = h.events.lock().unwrap();
    assert_eq!(events.signs.len(), 1);
    assert!(events.sent.iter().all(|raw| raw == &events.signs[0]));
    drop(events);
    assert!(is_noop(
        &h.stored()
            .await
            .network_data
            .get_evm_transaction_data()
            .unwrap()
    ));
}

#[tokio::test]
async fn release_conflict_and_lost_release_reply_recover_stored_bytes() {
    for lost_reply in [false, true] {
        let h = Harness::new(tx(TransactionStatus::Sent), false, None).await;
        h.events.lock().unwrap().fault = Some(("release", lost_reply));
        assert!(h
            .worker
            .submit_transaction(h.stored().await)
            .await
            .unwrap_err()
            .is_concurrent_update_conflict());
        assert!(h.events.lock().unwrap().sent.is_empty());
        h.recover(false).await;
        assert!(h.events.lock().unwrap().signs.is_empty());
    }
}

#[tokio::test]
async fn lost_save_reply_recovers_without_new_signature() {
    let h = Harness::new(tx(TransactionStatus::Submitted), false, None).await;
    h.events.lock().unwrap().fault = Some(("save", true));
    assert!(h
        .worker
        .resubmit_transaction(h.stored().await)
        .await
        .unwrap_err()
        .is_concurrent_update_conflict());
    assert!(h.events.lock().unwrap().sent.is_empty());
    assert_eq!(h.stored().await.hashes, ["A", "H1"]);
    h.recover(false).await;
    assert_eq!(h.events.lock().unwrap().signs.len(), 1);
}

#[tokio::test]
async fn cancel_during_send_makes_post_conflict_and_status_repairs_it() {
    let h = Harness::new(tx(TransactionStatus::Submitted), false, None).await;
    h.events.lock().unwrap().cancel_in_send = true;
    assert!(h
        .worker
        .resubmit_transaction(h.stored().await)
        .await
        .unwrap_err()
        .is_concurrent_update_conflict());
    assert_eq!(h.stored().await.hashes, ["A", "H1"]);
    assert!(h.stored().await.sent_at.is_none());
    h.recover(true).await;
    assert!(is_noop(
        &h.stored()
            .await
            .network_data
            .get_evm_transaction_data()
            .unwrap()
    ));
}

#[tokio::test]
async fn nonce_too_high_counts_after_release_and_save_and_queues_health() {
    for reprice in [false, true] {
        let h = Harness::new(tx(TransactionStatus::Sent), false, None).await;
        h.events.lock().unwrap().error = Some("nonce too high");
        for _ in 0..3 {
            h.age_payload(10000).await;
            if reprice {
                h.worker
                    .resubmit_transaction(h.stored().await)
                    .await
                    .unwrap();
            } else {
                h.worker.submit_transaction(h.stored().await).await.unwrap();
            }
        }
        assert_eq!(h.stored().await.metadata.unwrap().nonce_too_high_retries, 3);
        assert_eq!(h.events.lock().unwrap().health, 1);
        h.recover(false).await;
        assert_eq!(h.stored().await.metadata.unwrap().nonce_too_high_retries, 0);
    }
}

#[tokio::test]
async fn nonce_too_low_leaves_submitted_and_recovers_on_next_cycle() {
    for reprice in [false, true] {
        let h = Harness::new(tx(TransactionStatus::Sent), false, None).await;
        h.events.lock().unwrap().error = Some("nonce too low");
        if reprice {
            h.worker
                .resubmit_transaction(h.stored().await)
                .await
                .unwrap();
        } else {
            h.worker.submit_transaction(h.stored().await).await.unwrap();
        }
        assert_eq!(h.stored().await.status, TransactionStatus::Submitted);
        assert!(h.stored().await.sent_at.is_none());
        h.recover(false).await;
    }
}

#[tokio::test]
async fn timer_readers_accept_missing_sent_at_and_sent_status() {
    let mut t = tx(TransactionStatus::Submitted);
    t.hashes.push("B".into());
    let h = Harness::new(t, false, None).await;
    h.age_payload(30).await;
    h.cycle().await;
    h.run_job(TransactionCommand::Submit).await;
    h.patch(TransactionUpdateRequest {
        status: Some(TransactionStatus::Sent),
        ..Default::default()
    })
    .await;
    assert!(!h.worker.should_resubmit(&h.stored().await).await.unwrap());
    h.age_payload(10000).await;
    assert!(h.worker.should_resubmit(&h.stored().await).await.unwrap());
}

#[tokio::test]
async fn sixty_failed_saves_and_one_accepted_send_do_not_trip_valve() {
    let h = Harness::new(tx(TransactionStatus::Submitted), true, None).await;
    h.worker.submit_transaction(h.stored().await).await.unwrap();
    for _ in 0..60 {
        // The synchronous mock bridge must not exhaust Tokio's cooperative budget.
        tokio::task::yield_now().await;
        // Unsent bytes need the four-interval safety net for another blind reprice.
        h.age_payload(90).await;
        h.events.lock().unwrap().error = Some("transport");
        assert!(h
            .worker
            .resubmit_transaction(h.stored().await)
            .await
            .is_err());
        // Cross both boundaries after every failure. A duplicate job resends
        // the unsent payload, but cannot sign before its next timer.
        let before = h.stored().await;
        h.cycle().await;
        assert!(h.worker.resubmit_transaction(before.clone()).await.is_err());
        let t = h.stored().await;
        assert_eq!(t.hashes, before.hashes);
        assert_eq!(t.sent_at, before.sent_at);
        assert_eq!(t.priced_at, before.priced_at);
        assert_eq!(
            h.events.lock().unwrap().sent.last(),
            t.network_data
                .get_evm_transaction_data()
                .unwrap()
                .raw
                .as_ref()
        );
        assert!(t.sent_at.is_some());
        assert!(t.priced_at.is_some());
        assert_eq!(t.hashes.len(), h.events.lock().unwrap().signs.len() + 1);
        assert!(!too_many_attempts(&t));
    }
    assert_eq!(h.stored().await.metadata.unwrap().accepted_sends, 1);
    h.events.lock().unwrap().error = None;
    h.age_payload(30).await;
    h.cycle().await;
    h.run_job(TransactionCommand::Resubmit).await;
    let t = h.stored().await;
    assert_eq!(t.metadata.unwrap().accepted_sends, 2);
    assert!(!is_noop(
        &t.network_data.get_evm_transaction_data().unwrap()
    ));
}

#[tokio::test]
async fn accepted_count_grows_only_on_ok_and_hashes_stay_unique() {
    let h = Harness::new(tx(TransactionStatus::Submitted), false, None).await;
    h.events.lock().unwrap().same_signature = true;
    for message in [None, Some("already known")] {
        h.age_payload(10000).await;
        h.events.lock().unwrap().error = message;
        h.worker
            .resubmit_transaction(h.stored().await)
            .await
            .unwrap();
        assert_eq!(h.stored().await.hashes, ["A"]);
        assert!(h.stored().await.sent_at.is_some());
        assert_eq!(h.stored().await.metadata.unwrap().accepted_sends, 1);
        h.cycle().await;
        h.run_job(TransactionCommand::Resubmit).await;
        assert_eq!(h.stored().await.hashes, ["A"]);
        assert!(h.stored().await.sent_at.is_some());
        assert!(h.stored().await.priced_at.is_some());
    }
}

fn replacement() -> NetworkTransactionRequest {
    NetworkTransactionRequest::Evm(EvmTransactionRequest {
        to: Some("0x0000000000000000000000000000000000000003".into()),
        value: U256::from(2),
        gas_limit: Some(21000),
        gas_price: Some(40_000_000_000),
        ..Default::default()
    })
}

#[tokio::test]
async fn replace_saves_hash_keeps_status_and_queues_submit() {
    for status in [TransactionStatus::Sent, TransactionStatus::Submitted] {
        let h = Harness::new(tx(status.clone()), false, None).await;
        let replaced = h
            .worker
            .replace_transaction(h.stored().await, replacement())
            .await
            .unwrap();
        assert_eq!(replaced.status, status);
        assert_eq!(replaced.hashes, ["A", "H1"]);
        assert!(h.events.lock().unwrap().sent.is_empty());
        assert!(matches!(
            h.events.lock().unwrap().jobs.as_slice(),
            [TransactionCommand::Submit]
        ));
        h.run_job(TransactionCommand::Submit).await;
        assert_eq!(h.events.lock().unwrap().signs.len(), 1);
        assert_eq!(h.events.lock().unwrap().sent, [vec![1]]);
    }
}

/// Prepare signs a Pending record, so a replace saves only the request.
#[tokio::test]
async fn replace_of_pending_saves_request_without_signing() {
    let mut initial = tx(TransactionStatus::Pending);
    let mut data = initial.network_data.get_evm_transaction_data().unwrap();
    (data.nonce, data.hash, data.raw) = (None, None, None);
    initial.network_data = NetworkTransactionData::Evm(data);
    (initial.hashes, initial.priced_at) = (vec![], None);
    let h = Harness::new(initial, false, None).await;
    let replaced = h
        .worker
        .replace_transaction(h.stored().await, replacement())
        .await
        .unwrap();
    assert_eq!(replaced.status, TransactionStatus::Pending);
    assert!(replaced.hashes.is_empty());
    assert!(replaced.priced_at.is_none());
    let data = replaced.network_data.get_evm_transaction_data().unwrap();
    assert_eq!(
        data.to.as_deref(),
        Some("0x0000000000000000000000000000000000000003")
    );
    assert!(data.raw.is_none() && data.hash.is_none());
    let events = h.events.lock().unwrap();
    assert!(events.signs.is_empty() && events.sent.is_empty() && events.jobs.is_empty());
}

/// Nothing was broadcast for a Pending record, so its replacement takes the market
/// price even when a minimum bump would not fit under the cap.
#[tokio::test]
async fn replace_of_pending_near_cap_uses_market_price() {
    const GWEI: u128 = 1_000_000_000;
    for legacy in [true, false] {
        for status in [TransactionStatus::Pending, TransactionStatus::Submitted] {
            let mut initial = tx(status.clone());
            let mut data = initial.network_data.get_evm_transaction_data().unwrap();
            let mut market = price();
            if legacy {
                data.gas_price = Some(95 * GWEI);
                market.gas_price = Some(80 * GWEI);
            } else {
                data.gas_price = None;
                data.max_fee_per_gas = Some(95 * GWEI);
                data.max_priority_fee_per_gas = Some(2 * GWEI);
                market.gas_price = None;
                market.max_fee_per_gas = Some(80 * GWEI);
                market.max_priority_fee_per_gas = Some(GWEI);
            }
            if status == TransactionStatus::Pending {
                (data.nonce, data.hash, data.raw) = (None, None, None);
                (initial.hashes, initial.priced_at) = (vec![], None);
            }
            initial.network_data = NetworkTransactionData::Evm(data);

            let policy = RelayerEvmPolicy {
                gas_price_cap: Some(100 * GWEI),
                ..Default::default()
            };
            let h = Harness::with_policy(initial, false, None, policy).await;
            h.events.lock().unwrap().market = Some(market.clone());

            let result = h
                .worker
                .replace_transaction(h.stored().await, replacement())
                .await;
            if status == TransactionStatus::Pending {
                let data = result
                    .unwrap()
                    .network_data
                    .get_evm_transaction_data()
                    .unwrap();
                assert_eq!(data.gas_price, market.gas_price);
                assert_eq!(data.max_fee_per_gas, market.max_fee_per_gas);
                assert_eq!(
                    data.max_priority_fee_per_gas,
                    market.max_priority_fee_per_gas
                );
            } else {
                // A broadcast transaction still needs the bump, which the cap rules out
                assert!(result
                    .unwrap_err()
                    .to_string()
                    .contains("exceeds gas price cap"));
            }
        }
    }
}

#[tokio::test]
async fn canceled_submitted_transaction_ends_by_original_receipt() {
    let h = Harness::new(tx(TransactionStatus::Submitted), false, None).await;
    h.worker.cancel_transaction(h.stored().await).await.unwrap();
    h.events.lock().unwrap().receipt = true;
    h.cycle().await;
    assert_eq!(h.stored().await.status, TransactionStatus::Confirmed);
}

#[tokio::test]
async fn sent_retries_stored_bytes_before_timer_and_noop_queues_reprice() {
    let h = Harness::new(tx(TransactionStatus::Sent), false, None).await;
    h.age_payload(30).await;
    h.cycle().await;
    assert!(matches!(
        h.events.lock().unwrap().jobs.as_slice(),
        [TransactionCommand::Submit]
    ));
    h.run_job(TransactionCommand::Submit).await;
    assert!(h.events.lock().unwrap().signs.is_empty());
    let mut initial = tx(TransactionStatus::Sent);
    initial.valid_until = Some((Utc::now() - Duration::seconds(1)).to_rfc3339());
    let h = Harness::new(initial, false, None).await;
    h.cycle().await;
    assert!(matches!(
        h.events.lock().unwrap().jobs.as_slice(),
        [TransactionCommand::Resubmit]
    ));
    h.run_job(TransactionCommand::Resubmit).await;
    assert!(is_noop(
        &h.stored()
            .await
            .network_data
            .get_evm_transaction_data()
            .unwrap()
    ));
}

#[tokio::test]
async fn cancel_while_signing_prevents_save_and_broadcast() {
    let reached = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let h = Harness::new(
        tx(TransactionStatus::Sent),
        false,
        Some((reached.clone(), release.clone())),
    )
    .await;
    let snapshot = h.stored().await;
    let (resubmit, ()) = tokio::join!(h.worker.resubmit_transaction(snapshot), async {
        reached.notified().await;
        h.worker.cancel_transaction(h.stored().await).await.unwrap();
        release.notify_one();
    });
    assert!(resubmit.unwrap_err().is_concurrent_update_conflict());
    assert!(h.events.lock().unwrap().sent.is_empty());
    h.recover(true).await;
    let events = h.events.lock().unwrap();
    assert_eq!(events.sent, [events.signs[1].clone()]);
}

#[test]
fn backoff_only_clamps_overflow_and_metadata_defaults_to_zero() {
    assert_eq!(
        crate::utils::get_resubmit_timeout_with_backoff(1000, usize::MAX),
        i64::MAX
    );
    assert_eq!(
        crate::utils::get_resubmit_timeout_with_backoff(1000, 6),
        32000
    );
    assert_eq!(
        crate::utils::get_resubmit_timeout_with_backoff(1000, 7),
        64000
    );
    let metadata: crate::models::TransactionMetadata = serde_json::from_str("{}").unwrap();
    assert_eq!(metadata.accepted_sends, 0);
}

#[tokio::test]
async fn prepare_uses_saved_payload_and_sent_status() {
    let mut initial = tx(TransactionStatus::Pending);
    initial.hashes.clear();
    let mut data = initial.network_data.get_evm_transaction_data().unwrap();
    data.hash = None;
    data.raw = None;
    initial.network_data = NetworkTransactionData::Evm(data);
    let h = Harness::new(initial, false, None).await;
    let prepared = h
        .worker
        .prepare_transaction(h.stored().await)
        .await
        .unwrap();
    assert_eq!(prepared.status, TransactionStatus::Sent);
    assert_eq!(prepared.hashes, ["H1"]);
    assert!(prepared.priced_at.is_some());
    assert!(h.events.lock().unwrap().sent.is_empty());
    h.run_job(TransactionCommand::Submit).await;
    assert_eq!(h.events.lock().unwrap().sent, [vec![1]]);
}

#[tokio::test]
async fn lost_post_reply_resends_bytes_and_preserves_saved_hashes() {
    let h = Harness::new(tx(TransactionStatus::Sent), false, None).await;
    h.events.lock().unwrap().fault = Some(("post", false));
    assert!(h
        .worker
        .submit_transaction(h.stored().await)
        .await
        .unwrap_err()
        .is_concurrent_update_conflict());
    assert_eq!(h.events.lock().unwrap().sent, [vec![0]]);
    assert!(h.stored().await.sent_at.is_none());
    h.recover(false).await;
    assert!(h.events.lock().unwrap().signs.is_empty());
}

#[tokio::test]
async fn pending_cancel_blocks_all_queued_workers() {
    let h = Harness::new(tx(TransactionStatus::Pending), false, None).await;
    let old = h.stored().await;
    h.worker.cancel_transaction(old.clone()).await.unwrap();
    h.cycle().await;
    h.run_job(TransactionCommand::Submit).await;
    h.run_job(TransactionCommand::Resubmit).await;
    assert_eq!(h.stored().await.status, TransactionStatus::Canceled);
    assert!(h.events.lock().unwrap().sent.is_empty());
    assert!(h.events.lock().unwrap().signs.is_empty());
}

#[test]
fn unsent_and_timer_fallbacks_cover_old_records() {
    let mut t = tx(TransactionStatus::Submitted);
    assert!(is_unsent(&t).unwrap());
    t.sent_at = Some(Utc::now().to_rfc3339());
    assert!(!is_unsent(&t).unwrap());
    t.priced_at = None;
    assert!(!is_unsent(&t).unwrap());
    assert!(
        crate::domain::transaction::evm::get_age_since_priced(&t).unwrap() < Duration::seconds(1)
    );
    t.sent_at = None;
    assert!(
        crate::domain::transaction::evm::get_age_since_priced(&t).unwrap() > Duration::hours(1)
    );
}

#[tokio::test]
async fn unsent_submitted_behind_nonce_gap_sends_nothing() {
    let mut initial = tx(TransactionStatus::Submitted);
    if let NetworkTransactionData::Evm(ref mut data) = initial.network_data {
        data.nonce = Some(9);
    }
    let h = Harness::new(initial, false, None).await;
    h.age_payload(30).await;
    h.cycle().await;
    assert!(h.events.lock().unwrap().jobs.is_empty());
    assert!(h.events.lock().unwrap().sent.is_empty());
    h.cycle().await;
    assert!(h.events.lock().unwrap().jobs.is_empty());
}

#[tokio::test]
async fn price_cap_resends_saved_unsent_bytes() {
    let h = Harness::new(tx(TransactionStatus::Submitted), false, None).await;
    h.worker.submit_transaction(h.stored().await).await.unwrap();
    h.age_payload(10000).await;
    h.events.lock().unwrap().error = Some("transport");
    assert!(h
        .worker
        .resubmit_transaction(h.stored().await)
        .await
        .is_err());
    {
        let mut events = h.events.lock().unwrap();
        events.error = None;
        events.cap_hit = true;
    }
    h.age_payload(10000).await;
    h.cycle().await;
    let jobs = h.events.lock().unwrap().jobs.clone();
    assert!(matches!(jobs.as_slice(), [TransactionCommand::Resubmit]));
    h.run_job(TransactionCommand::Resubmit).await;
    let t = h.stored().await;
    assert_eq!(h.events.lock().unwrap().signs.len(), 1);
    assert_eq!(h.events.lock().unwrap().sent.last(), Some(&vec![1u8]));
    assert_eq!(t.hashes, ["A", "H1"]);
    assert!(!is_unsent(&t).unwrap());
}

#[tokio::test]
async fn young_unsent_record_gets_no_resend() {
    let h = Harness::new(tx(TransactionStatus::Submitted), false, None).await;
    h.age_payload(10).await;
    h.cycle().await;
    assert!(h.events.lock().unwrap().jobs.is_empty());
    h.age_payload(30).await;
    h.cycle().await;
    assert!(matches!(
        h.events.lock().unwrap().jobs.as_slice(),
        [TransactionCommand::Submit]
    ));
}

fn rpc_error(code: i64, message: &str) -> ProviderError {
    ProviderError::RpcErrorCode {
        code,
        message: message.into(),
        data: None,
    }
}

#[tokio::test]
async fn due_transport_probe_keeps_hash_fee_and_price_time() {
    // Even a non-transient HTTP error or an untyped rejection is not proof
    // that a node rejected these bytes.
    for error in [
        ProviderError::Timeout,
        ProviderError::RateLimited,
        ProviderError::BadGateway,
        ProviderError::TransportError("connection reset".into()),
        ProviderError::RequestError {
            status_code: 400,
            error: "rejected".into(),
        },
        ProviderError::Other("transaction underpriced".into()),
    ] {
        let h = Harness::new(tx(TransactionStatus::Submitted), false, None).await;
        h.age_payload(200).await;
        let before = h.stored().await;
        h.events.lock().unwrap().typed_error = Some(error);
        assert!(h.worker.resubmit_transaction(before.clone()).await.is_err());
        let after = h.stored().await;
        assert_eq!(after.hashes, before.hashes);
        assert_eq!(after.sent_at, before.sent_at);
        assert_eq!(after.priced_at, before.priced_at);
        assert_eq!(
            serde_json::to_value(&after.network_data).unwrap(),
            serde_json::to_value(&before.network_data).unwrap()
        );
        assert!(h.events.lock().unwrap().signs.is_empty());
        assert_eq!(h.events.lock().unwrap().sent, [vec![0]]);
        // The timer is still due. The next status cycle probes and accepts A.
        h.cycle().await;
        assert!(matches!(
            h.events.lock().unwrap().jobs.as_slice(),
            [TransactionCommand::Resubmit]
        ));
        h.run_job(TransactionCommand::Resubmit).await;
        let repaired = h.stored().await;
        assert_eq!(repaired.hashes, before.hashes);
        assert_eq!(repaired.priced_at, before.priced_at);
        assert!(repaired.sent_at.is_some());
        assert_eq!(h.events.lock().unwrap().sent, [vec![0], vec![0]]);
        assert!(h.events.lock().unwrap().signs.is_empty());
    }
}

#[tokio::test]
async fn due_node_rejection_reprices_in_same_job_using_released_version() {
    let h = Harness::new(tx(TransactionStatus::Sent), false, None).await;
    h.age_payload(200).await;
    let before = h.stored().await;
    h.events.lock().unwrap().typed_error = Some(rpc_error(-32000, "transaction underpriced"));
    let after = h.worker.resubmit_transaction(before.clone()).await.unwrap();
    assert_eq!(after.hashes, ["A", "H1"]);
    assert_eq!(after.version, before.version + 3); // release, save, post
    assert_ne!(after.priced_at, before.priced_at);
    assert!(after.sent_at.is_some());
    assert_eq!(
        after
            .network_data
            .get_evm_transaction_data()
            .unwrap()
            .gas_price,
        price().gas_price
    );
    assert_eq!(h.events.lock().unwrap().signs, [vec![1]]);
    assert_eq!(h.events.lock().unwrap().sent, [vec![0], vec![1]]);
}

#[tokio::test]
async fn due_accepted_or_known_probe_records_send_without_signing() {
    for error in [None, Some(rpc_error(-32000, "already known"))] {
        let h = Harness::new(tx(TransactionStatus::Submitted), false, None).await;
        h.age_payload(200).await;
        let before = h.stored().await;
        let accepted = error.is_none();
        h.events.lock().unwrap().typed_error = error;
        let after = h.worker.resubmit_transaction(before.clone()).await.unwrap();
        assert_eq!(after.hashes, before.hashes);
        assert_eq!(after.priced_at, before.priced_at);
        assert!(after.sent_at.is_some());
        assert_eq!(after.metadata.unwrap().accepted_sends, u64::from(accepted));
        assert!(h.events.lock().unwrap().signs.is_empty());
        assert_eq!(h.events.lock().unwrap().sent, [vec![0]]);
    }
}

fn underpriced() -> Option<ProviderError> {
    Some(rpc_error(-32000, "replacement transaction underpriced"))
}

/// The node refused stored bytes: no send is recorded and no successor is
/// linked. The next due job reprices.
#[tokio::test]
async fn underpriced_stored_bytes_stay_unsent_and_reprice() {
    let mut record = tx(TransactionStatus::Submitted);
    // A was accepted; B (the stored bytes) was saved later and never accepted.
    record.sent_at = Some((Utc::now() - Duration::seconds(70)).to_rfc3339());
    record.priced_at = Some((Utc::now() - Duration::seconds(60)).to_rfc3339());
    let h = Harness::new(record, true, None).await;
    add_arbitrum_successor(&h).await;
    let before = h.stored().await;
    h.events.lock().unwrap().typed_error = underpriced();
    assert!(h.worker.submit_transaction(before.clone()).await.is_err());
    let after = h.stored().await;
    assert_eq!(after.sent_at, before.sent_at);
    assert!(is_unsent(&after).unwrap());
    assert_eq!(after.metadata.unwrap_or_default().accepted_sends, 0);
    assert!(
        h.events.lock().unwrap().jobs.is_empty(),
        "no successor link"
    );
    assert_eq!(h.events.lock().unwrap().sent, [vec![0]]);
    // The Arbitrum timer is due: the probe is refused again and the job reprices.
    h.events.lock().unwrap().typed_error = underpriced();
    h.run_job(TransactionCommand::Resubmit).await;
    assert_eq!(h.events.lock().unwrap().signs, [vec![1]]);
    assert_eq!(h.stored().await.hashes, ["A", "H1"]);
}

/// The node refused repriced bytes: no send is recorded and no successor is
/// linked. The next due job reprices again.
#[tokio::test]
async fn underpriced_repriced_bytes_stay_unsent_and_reprice() {
    let mut record = tx(TransactionStatus::Submitted);
    // A was accepted long ago: the resubmit reprices.
    record.sent_at = Some((Utc::now() - Duration::minutes(59)).to_rfc3339());
    let h = Harness::new(record, true, None).await;
    add_arbitrum_successor(&h).await;
    let before = h.stored().await;
    h.events.lock().unwrap().typed_error = underpriced();
    h.worker.resubmit_transaction(before.clone()).await.unwrap();
    let after = h.stored().await;
    assert_eq!(after.hashes, ["A", "H1"]);
    assert_eq!(after.sent_at, before.sent_at);
    assert!(is_unsent(&after).unwrap());
    assert_eq!(after.metadata.unwrap_or_default().accepted_sends, 0);
    assert!(
        h.events.lock().unwrap().jobs.is_empty(),
        "no successor link"
    );
    // Once the timer is due, the probe of H1 is refused again and the job reprices.
    h.age_payload(30).await;
    h.events.lock().unwrap().typed_error = underpriced();
    h.run_job(TransactionCommand::Resubmit).await;
    assert_eq!(h.events.lock().unwrap().signs, [vec![1], vec![2]]);
    assert_eq!(h.stored().await.hashes, ["A", "H1", "H2"]);
}

#[tokio::test]
async fn net_reprices_without_probe_after_four_backed_off_intervals() {
    for rollup in [false, true] {
        let mut initial = tx(TransactionStatus::Submitted);
        initial.hashes.push("old".into());
        let h = Harness::new(initial, rollup, None).await;
        // Two hashes: Fast = 180 s * 2; Arbitrum = 20 s without backoff.
        let interval = if rollup { 20 } else { 360 };
        for age in [interval + 1, 4 * interval - 1, 4 * interval + 1] {
            h.age_payload(age).await;
            h.events.lock().unwrap().error = Some("transport");
            let before = h.stored().await;
            let sends = h.events.lock().unwrap().sent.len();
            assert!(h.worker.resubmit_transaction(before.clone()).await.is_err());
            let after = h.stored().await;
            assert_eq!(after.sent_at, before.sent_at);
            if age < 4 * interval {
                assert_eq!(after.hashes, before.hashes);
                assert_eq!(after.priced_at, before.priced_at);
                assert_eq!(h.events.lock().unwrap().sent[sends..], [vec![0]]);
            } else {
                assert_eq!(after.hashes, ["A", "old", "H1"]);
                assert_ne!(after.priced_at, before.priced_at);
                assert_eq!(h.events.lock().unwrap().sent[sends..], [vec![1]]);
            }
            // One more status cycle and worker after each failed send, still in
            // the outage. Before the net it probes A; after the net it resends B.
            if age > 4 * interval {
                h.age_payload(30).await;
            }
            let before = h.stored().await;
            h.cycle().await;
            let jobs = h.events.lock().unwrap().jobs.clone();
            assert_eq!(jobs.len(), 1);
            let result = match jobs[0] {
                TransactionCommand::Resubmit => h.worker.resubmit_transaction(before.clone()).await,
                TransactionCommand::Submit | TransactionCommand::Resend => {
                    h.worker.submit_transaction(before.clone()).await
                }
                _ => panic!("unexpected job"),
            };
            assert!(result.is_err());
            let after = h.stored().await;
            assert_eq!(after.hashes, before.hashes);
            assert_eq!(after.sent_at, before.sent_at);
            assert_eq!(after.priced_at, before.priced_at);
            assert_eq!(
                h.events.lock().unwrap().sent.last(),
                after
                    .network_data
                    .get_evm_transaction_data()
                    .unwrap()
                    .raw
                    .as_ref()
            );
        }
        assert_eq!(h.events.lock().unwrap().signs, [vec![1]]);
        h.recover(false).await;
    }
}

#[tokio::test]
async fn due_unknown_internal_rpc_error_is_no_answer() {
    // Only -32000 and -32003 are node rejections of the bytes.
    for (code, message) in [
        (-32603, "unknown backend failure"),
        (-32601, "method not found"),
        (-32001, "quota exceeded"),
    ] {
        due_rpc_error_is_no_answer(code, message).await;
    }
}

async fn due_rpc_error_is_no_answer(code: i64, message: &str) {
    let h = Harness::new(tx(TransactionStatus::Submitted), false, None).await;
    h.age_payload(200).await;
    let before = h.stored().await;
    h.events.lock().unwrap().typed_error = Some(rpc_error(code, message));
    assert!(h.worker.resubmit_transaction(before.clone()).await.is_err());
    let after = h.stored().await;
    assert_eq!(after.hashes, before.hashes);
    assert_eq!(after.sent_at, before.sent_at);
    assert_eq!(after.priced_at, before.priced_at);
    assert_eq!(
        serde_json::to_value(&after.network_data).unwrap(),
        serde_json::to_value(&before.network_data).unwrap()
    );
    assert_eq!(h.events.lock().unwrap().sent, [vec![0]]);
    h.cycle().await;
    h.run_job(TransactionCommand::Resubmit).await;
    let after = h.stored().await;
    assert_eq!(after.hashes, before.hashes);
    assert_eq!(after.priced_at, before.priced_at);
    assert!(after.sent_at.is_some());
    assert!(h.events.lock().unwrap().signs.is_empty());
    assert_eq!(h.events.lock().unwrap().sent, [vec![0], vec![0]]);
}

#[tokio::test]
async fn consecutive_resubmit_jobs_after_rejection_add_one_hash() {
    for lost_reply in [false, true] {
        let h = Harness::new(tx(TransactionStatus::Submitted), false, None).await;
        h.age_payload(200).await;
        h.events.lock().unwrap().typed_error = Some(rpc_error(-32000, "fee too low"));
        // Fail the send of the repriced bytes, then run the duplicate job.
        h.events.lock().unwrap().error = Some("transport");
        assert!(h
            .worker
            .resubmit_transaction(h.stored().await)
            .await
            .is_err());
        h.age_payload(30).await;
        let before = h.stored().await;
        assert_eq!(before.hashes, ["A", "H1"]);
        assert!(before.sent_at.is_none());
        h.cycle().await;
        assert!(matches!(
            h.events.lock().unwrap().jobs.as_slice(),
            [TransactionCommand::Submit]
        ));
        h.events.lock().unwrap().error = None;
        let after = h.worker.resubmit_transaction(before.clone()).await.unwrap();
        assert_eq!(after.hashes, before.hashes);
        assert_eq!(after.priced_at, before.priced_at);
        assert!(after.sent_at.is_some());
        assert_eq!(h.events.lock().unwrap().signs, [vec![1]]);
        assert_eq!(h.events.lock().unwrap().sent, [vec![0], vec![1], vec![1]]);
        // Also exercise the probe's second-write conflict, applied and unapplied.
        let h = Harness::new(tx(TransactionStatus::Submitted), false, None).await;
        h.age_payload(200).await;
        h.events.lock().unwrap().typed_error = Some(rpc_error(-32000, "fee too low"));
        h.events.lock().unwrap().fault = Some(("save", lost_reply));
        assert!(h
            .worker
            .resubmit_transaction(h.stored().await)
            .await
            .unwrap_err()
            .is_concurrent_update_conflict());
        let faulted = h.stored().await;
        assert_eq!(faulted.hashes.len(), if lost_reply { 2 } else { 1 });
        assert!(faulted.sent_at.is_none());
        assert_eq!(h.events.lock().unwrap().sent, [vec![0]]);
        h.recover(false).await;
    }
}

#[tokio::test]
async fn late_acceptance_waits_full_interval_from_sent_at() {
    let h = Harness::new(tx(TransactionStatus::Submitted), false, None).await;
    h.age_payload(700).await; // Timer due, net not due.
    h.run_job(TransactionCommand::Resubmit).await;
    let accepted = h.stored().await;
    assert_eq!(accepted.hashes, ["A"]);
    assert!(accepted.sent_at.as_ref().unwrap() > accepted.priced_at.as_ref().unwrap());
    assert!(!h.worker.should_resubmit(&accepted).await.unwrap());
    h.patch(TransactionUpdateRequest {
        sent_at: Some((Utc::now() - Duration::seconds(170)).to_rfc3339()),
        ..Default::default()
    })
    .await;
    h.cycle().await;
    assert!(h.events.lock().unwrap().jobs.is_empty());
    h.run_job(TransactionCommand::Resubmit).await; // A queued duplicate also waits.
    assert!(h.events.lock().unwrap().signs.is_empty());
    assert_eq!(h.stored().await.priced_at, accepted.priced_at);
    h.patch(TransactionUpdateRequest {
        sent_at: Some((Utc::now() - Duration::seconds(190)).to_rfc3339()),
        ..Default::default()
    })
    .await;
    h.cycle().await;
    assert!(matches!(
        h.events.lock().unwrap().jobs.as_slice(),
        [TransactionCommand::Resubmit]
    ));
    h.run_job(TransactionCommand::Resubmit).await;
    let after = h.stored().await;
    assert_eq!(after.hashes, ["A", "H1"]);
    assert_ne!(after.priced_at, accepted.priced_at);
    assert!(after.sent_at.as_ref().unwrap() >= after.priced_at.as_ref().unwrap());
    assert_eq!(h.events.lock().unwrap().sent, [vec![0], vec![1]]);
}

#[tokio::test]
async fn due_nonce_probe_keeps_existing_recovery_without_repricing() {
    for message in ["nonce too high", "nonce too low"] {
        let h = Harness::new(tx(TransactionStatus::Sent), false, None).await;
        h.age_payload(200).await;
        let before = h.stored().await;
        h.events.lock().unwrap().typed_error = Some(rpc_error(-32000, message));
        h.run_job(TransactionCommand::Resubmit).await;
        let after = h.stored().await;
        assert_eq!(after.hashes, before.hashes);
        assert_eq!(after.priced_at, before.priced_at);
        assert_eq!(after.sent_at, before.sent_at);
        assert!(h.events.lock().unwrap().signs.is_empty());
        assert_eq!(h.events.lock().unwrap().sent, [vec![0]]);
        if message == "nonce too high" {
            assert_eq!(after.metadata.unwrap().nonce_too_high_retries, 1);
        } else {
            assert!(after.status_reason.unwrap().contains("NonceTooLow"));
        }
        h.cycle().await;
        h.run_job(TransactionCommand::Resubmit).await;
        let after = h.stored().await;
        assert_eq!(after.hashes, before.hashes);
        assert_eq!(after.priced_at, before.priced_at);
        assert!(after.sent_at.is_some());
        assert_eq!(h.events.lock().unwrap().sent, [vec![0], vec![0]]);
    }
}

#[tokio::test]
async fn refused_bump_after_rejected_probe_sends_once() {
    let h = Harness::new(tx(TransactionStatus::Sent), false, None).await;
    h.age_payload(200).await;
    let before = h.stored().await;
    {
        let mut events = h.events.lock().unwrap();
        events.typed_error = Some(rpc_error(-32000, "transaction underpriced"));
        events.cap_hit = true;
    }
    let after = h.worker.resubmit_transaction(before.clone()).await.unwrap();
    assert_eq!(after.hashes, before.hashes);
    assert!(h.events.lock().unwrap().signs.is_empty());
    assert_eq!(h.events.lock().unwrap().sent, [vec![0]]);
}

#[tokio::test]
async fn expired_unsent_submitted_becomes_noop_without_send() {
    let mut initial = tx(TransactionStatus::Submitted);
    initial.valid_until = Some((Utc::now() - Duration::seconds(1)).to_rfc3339());
    let h = Harness::new(initial, false, None).await;
    h.age_payload(30).await;
    h.cycle().await;
    assert!(matches!(
        h.events.lock().unwrap().jobs.as_slice(),
        [TransactionCommand::Resubmit]
    ));
    let data = h
        .stored()
        .await
        .network_data
        .get_evm_transaction_data()
        .unwrap();
    assert!(is_noop(&data));
    assert!(data.raw.is_none());
    assert!(h.events.lock().unwrap().sent.is_empty());
}

#[tokio::test]
async fn release_saves_hash_of_bytes_from_older_version() {
    let mut initial = tx(TransactionStatus::Sent);
    if let NetworkTransactionData::Evm(ref mut data) = initial.network_data {
        data.hash = Some("B".into());
        data.raw = Some(vec![9]);
    }
    let h = Harness::new(initial, false, None).await;
    h.run_job(TransactionCommand::Submit).await;
    assert_eq!(h.stored().await.hashes, ["A", "B"]);
    assert_eq!(h.events.lock().unwrap().sent, [vec![9]]);
}

#[tokio::test]
async fn failed_reprice_after_net_sends_saved_bytes() {
    let h = Harness::new(tx(TransactionStatus::Submitted), false, None).await;
    h.age_payload(10000).await;
    h.events.lock().unwrap().low_balance = true;
    let before = h.stored().await;
    let after = h.worker.resubmit_transaction(before.clone()).await.unwrap();
    assert!(h.events.lock().unwrap().signs.is_empty());
    assert_eq!(h.events.lock().unwrap().sent, [vec![0]]);
    assert_eq!(after.hashes, before.hashes);
    assert!(!is_unsent(&h.stored().await).unwrap());
}

#[tokio::test]
async fn duplicate_submit_after_acceptance_sends_nothing() {
    let h = Harness::new(tx(TransactionStatus::Sent), false, None).await;
    h.run_job(TransactionCommand::Submit).await;
    let accepted = h.stored().await;
    assert!(!is_unsent(&accepted).unwrap());
    h.run_job(TransactionCommand::Submit).await;
    let after = h.stored().await;
    assert_eq!(h.events.lock().unwrap().sent, [vec![0]]);
    assert_eq!(after.sent_at, accepted.sent_at);
    assert_eq!(after.metadata, accepted.metadata);
}

fn breaker_context(consecutive: u32, total: u32) -> StatusCheckContext {
    StatusCheckContext::new(consecutive, total, total, 25, 75, NetworkType::Evm)
}

#[tokio::test]
async fn outage_breaker_keeps_never_accepted_payload() {
    let h = Harness::new(tx(TransactionStatus::Submitted), false, None).await;
    h.age_payload(30).await;
    h.events.lock().unwrap().receipt_error = true;
    let result = h
        .worker
        .handle_transaction_status(h.stored().await, Some(breaker_context(25, 25)))
        .await;
    assert!(result.is_err());
    let kept = h.stored().await;
    let data = kept.network_data.get_evm_transaction_data().unwrap();
    assert!(!is_noop(&data));
    assert_eq!(data.raw, Some(vec![0]));
    assert!(kept.noop_count.is_none());
    // The outage ends: the next check resends the saved bytes.
    h.events.lock().unwrap().receipt_error = false;
    h.worker
        .handle_transaction_status(h.stored().await, Some(breaker_context(26, 26)))
        .await
        .unwrap();
    assert!(matches!(
        h.events.lock().unwrap().jobs.as_slice(),
        [TransactionCommand::Submit]
    ));
    h.run_job(TransactionCommand::Submit).await;
    assert!(!is_unsent(&h.stored().await).unwrap());
}

/// A `Sent` record whose submit job has not run yet: a store or queue outage of
/// 25 checks does not cancel it, the total limit still does.
#[tokio::test]
async fn outage_breaker_keeps_never_sent_payload() {
    let h = Harness::new(tx(TransactionStatus::Sent), false, None).await;
    h.worker
        .handle_transaction_status(h.stored().await, Some(breaker_context(25, 25)))
        .await
        .unwrap();
    let kept = h.stored().await;
    let data = kept.network_data.get_evm_transaction_data().unwrap();
    assert!(!is_noop(&data));
    assert_eq!(data.raw, Some(vec![0]));
    assert!(kept.noop_count.is_none());

    h.worker
        .handle_transaction_status(h.stored().await, Some(breaker_context(25, 75)))
        .await
        .unwrap();
    let data = h
        .stored()
        .await
        .network_data
        .get_evm_transaction_data()
        .unwrap();
    assert!(is_noop(&data));
    assert!(h.events.lock().unwrap().sent.is_empty());
}

#[tokio::test]
async fn total_failure_limit_still_noops_never_accepted_payload() {
    let h = Harness::new(tx(TransactionStatus::Submitted), false, None).await;
    h.events.lock().unwrap().receipt_error = true;
    h.worker
        .handle_transaction_status(h.stored().await, Some(breaker_context(25, 75)))
        .await
        .unwrap();
    let data = h
        .stored()
        .await
        .network_data
        .get_evm_transaction_data()
        .unwrap();
    assert!(is_noop(&data));
    assert!(h.events.lock().unwrap().sent.is_empty());
}

/// A record whose payload a node accepted an hour ago and that a check marked
/// Mined.
fn mined() -> TransactionRepoModel {
    let mut record = tx(TransactionStatus::Mined);
    record.sent_at = Some((Utc::now() - Duration::minutes(59)).to_rfc3339());
    record
}

/// The breaker skips a Mined record, so a record at either limit still
/// confirms.
#[tokio::test]
async fn mined_record_at_total_failure_limit_is_still_checked() {
    for ctx in [breaker_context(0, 75), breaker_context(25, 25)] {
        let h = Harness::new(mined(), false, None).await;
        h.events.lock().unwrap().receipt = true;
        let result = h
            .worker
            .handle_transaction_status(h.stored().await, Some(ctx))
            .await
            .unwrap();
        assert_eq!(result.status, TransactionStatus::Confirmed);
        assert_eq!(h.stored().await.status, TransactionStatus::Confirmed);
    }
}

/// A cancel converted by the previous release: NOOP fields, but `raw`, hash and
/// signature still belong to the original transfer. Built from JSON without the
/// fields this release added, as the new code reads it from storage.
fn legacy_cancel(
    status: TransactionStatus,
    priced_at: Option<String>,
    sent_at: Option<String>,
) -> (TransactionRepoModel, Vec<u8>) {
    let mut record = tx(status);
    let mut data = record.network_data.get_evm_transaction_data().unwrap();
    let transfer_raw = signed_raw(&data, 99);
    data.raw = Some(transfer_raw.clone());
    data.signature = Some(EvmTransactionDataSignature {
        r: "r".into(),
        s: "s".into(),
        v: 1,
        sig: "sig".into(),
    });
    data.to = Some(data.from.clone());
    data.value = U256::from(0);
    data.data = Some("0x".into());
    assert!(is_noop(&data));
    record.network_data = NetworkTransactionData::Evm(data);
    record.is_canceled = Some(true);
    record.priced_at = priced_at;
    record.sent_at = sent_at;
    let mut json = serde_json::to_value(&record).unwrap();
    let object = json.as_object_mut().unwrap();
    object.remove("version");
    object.remove("metadata");
    (serde_json::from_value(json).unwrap(), transfer_raw)
}

fn assert_only_noop_bytes_sent(h: &Harness, transfer_raw: &[u8]) {
    let events = h.events.lock().unwrap();
    assert!(
        events.sent.iter().all(|raw| raw.as_slice() != transfer_raw),
        "the canceled transfer was broadcast"
    );
    assert!(events.sent.iter().all(|raw| events.signs.contains(raw)));
}

/// A direct submit of a legacy cancel does not send the transfer's bytes.
#[tokio::test]
async fn legacy_cancel_submit_does_not_send_transfer_bytes() {
    let (record, transfer_raw) = legacy_cancel(TransactionStatus::Sent, None, None);
    let h = Harness::new(record, false, None).await;
    h.worker.submit_transaction(h.stored().await).await.unwrap();
    assert!(h.events.lock().unwrap().sent.is_empty());
    assert_only_noop_bytes_sent(&h, &transfer_raw);
}

/// A young legacy `Sent` cancel signs the NOOP on its resubmit instead of
/// resending the stored bytes.
#[tokio::test]
async fn legacy_cancel_young_resubmit_signs_noop() {
    let priced = Some((Utc::now() - Duration::seconds(10)).to_rfc3339());
    let (record, transfer_raw) = legacy_cancel(TransactionStatus::Sent, priced, None);
    let h = Harness::new(record, false, None).await;
    h.run_job(TransactionCommand::Resubmit).await;
    assert_eq!(h.events.lock().unwrap().signs.len(), 1);
    assert_eq!(h.events.lock().unwrap().sent.len(), 1);
    assert_only_noop_bytes_sent(&h, &transfer_raw);
    let data = h
        .stored()
        .await
        .network_data
        .get_evm_transaction_data()
        .unwrap();
    assert!(is_noop(&data));
    assert_eq!(data.raw.as_ref(), h.events.lock().unwrap().sent.last());
}

/// An old legacy cancel whose reprice fails (price cap or balance) must not
/// fall back to sending the stored transfer bytes.
#[tokio::test]
async fn legacy_cancel_failed_reprice_does_not_send_transfer_bytes() {
    for low_balance in [false, true] {
        let (record, transfer_raw) = legacy_cancel(TransactionStatus::Sent, None, None);
        let h = Harness::new(record, false, None).await;
        {
            let mut events = h.events.lock().unwrap();
            events.cap_hit = !low_balance;
            events.low_balance = low_balance;
        }
        let result = h.worker.resubmit_transaction(h.stored().await).await;
        assert_eq!(result.is_err(), low_balance, "{result:?}");
        assert!(h.events.lock().unwrap().sent.is_empty());
        assert_only_noop_bytes_sent(&h, &transfer_raw);
    }
}

/// A legacy `Submitted` cancel whose last send is recent signs the NOOP on the
/// first resubmit; it does not wait for the price to age.
#[tokio::test]
async fn legacy_submitted_cancel_signs_noop_on_first_resubmit() {
    let priced = Some((Utc::now() - Duration::seconds(10)).to_rfc3339());
    let sent = Some((Utc::now() - Duration::seconds(5)).to_rfc3339());
    let (record, transfer_raw) = legacy_cancel(TransactionStatus::Submitted, priced, sent);
    let h = Harness::new(record, false, None).await;
    h.run_job(TransactionCommand::Resubmit).await;
    assert_eq!(h.events.lock().unwrap().signs.len(), 1);
    assert_eq!(h.events.lock().unwrap().sent.len(), 1);
    assert_only_noop_bytes_sent(&h, &transfer_raw);
}

fn signed_noop() -> TransactionRepoModel {
    let mut record = tx(TransactionStatus::Submitted);
    record.noop_count = Some(1);
    let mut data = record.network_data.get_evm_transaction_data().unwrap();
    data.to = Some(data.from.clone());
    data.value = U256::from(0);
    data.data = Some("0x".into());
    data.gas_limit = Some(24_680);
    data.raw = Some(signed_raw(&data, 50));
    record.network_data = NetworkTransactionData::Evm(data);
    record
}

/// A rejected Arbitrum NOOP keeps its nonce but needs a new posting-cost estimate.
#[tokio::test]
async fn rejected_arbitrum_noop_refreshes_gas_before_repricing() {
    for (code, message) in [
        (-32000, "intrinsic gas too low"),
        (
            -32003,
            "intrinsic gas too low: gas 24680, minimum needed 28000",
        ),
    ] {
        let h = Harness::new(signed_noop(), true, None).await;
        h.age_payload(30).await;
        let before = h.stored().await;
        {
            let mut events = h.events.lock().unwrap();
            events.typed_error = Some(rpc_error(code, message));
            events.noop_estimate = Some(Ok(28_000));
        }
        let after = h.worker.resubmit_transaction(before.clone()).await.unwrap();
        let data = after.network_data.get_evm_transaction_data().unwrap();
        assert_eq!(data.gas_limit, Some(30_800));
        assert_eq!(data.nonce, Some(7));
        assert_eq!(after.hashes, ["A", "H1"]);
        assert_eq!(after.version, before.version + 3); // release, save, accept
        let events = h.events.lock().unwrap();
        assert_eq!(events.priced_limit, data.gas_limit);
        assert_eq!(events.sent.len(), 2);
        assert_eq!(events.sent[1], signed_raw(&data, 1));
    }
}

#[tokio::test]
async fn failed_arbitrum_noop_estimate_preserves_rejected_payload() {
    for estimate in [Err(ProviderError::Timeout), Ok(0), Ok(21_000), Ok(u64::MAX)] {
        let h = Harness::new(signed_noop(), true, None).await;
        h.age_payload(30).await;
        let before = h.stored().await;
        {
            let mut events = h.events.lock().unwrap();
            events.typed_error = Some(rpc_error(-32000, "intrinsic gas too low"));
            events.noop_estimate = Some(estimate);
        }
        assert!(h.worker.resubmit_transaction(before.clone()).await.is_err());
        let after = h.stored().await;
        assert_eq!(after.hashes, before.hashes);
        assert_eq!(after.priced_at, before.priced_at);
        assert_eq!(after.sent_at, before.sent_at);
        let events = h.events.lock().unwrap();
        assert!(events.signs.is_empty());
        assert_eq!(events.sent.len(), 1);
    }
}

#[tokio::test]
async fn refreshed_noop_still_requires_sufficient_balance() {
    let h = Harness::new(signed_noop(), true, None).await;
    h.age_payload(30).await;
    {
        let mut events = h.events.lock().unwrap();
        events.typed_error = Some(rpc_error(-32000, "intrinsic gas too low"));
        events.noop_estimate = Some(Ok(28_000));
        events.low_balance = true;
    }
    assert!(h
        .worker
        .resubmit_transaction(h.stored().await)
        .await
        .is_err());
    assert_eq!(h.stored().await.hashes, ["A"]);
    let events = h.events.lock().unwrap();
    assert_eq!(events.priced_limit, Some(28_000)); // Even the plain estimate failed.
    assert!(events.signs.is_empty());
    assert_eq!(events.sent.len(), 1);
}

#[tokio::test]
async fn only_an_arbitrum_noop_intrinsic_gas_rejection_refreshes_gas() {
    let mut user_transfer = signed_noop();
    user_transfer.noop_count = None;
    for (record, arbitrum, error, reprice) in [
        (
            user_transfer,
            true,
            rpc_error(-32000, "intrinsic gas too low"),
            true,
        ),
        (signed_noop(), true, ProviderError::Timeout, false),
        (
            signed_noop(),
            true,
            rpc_error(-32603, "intrinsic gas too low"),
            false,
        ),
        (
            signed_noop(),
            true,
            rpc_error(-32000, "execution reverted: intrinsic gas too low"),
            true,
        ),
        (
            signed_noop(),
            false,
            rpc_error(-32000, "intrinsic gas too low"),
            true,
        ),
        (
            tx(TransactionStatus::Submitted),
            true,
            rpc_error(-32000, "intrinsic gas too low"),
            true,
        ),
    ] {
        let original_limit = record
            .network_data
            .get_evm_transaction_data()
            .unwrap()
            .gas_limit;
        let h = Harness::new(record, arbitrum, None).await;
        h.age_payload(if arbitrum { 30 } else { 200 }).await;
        h.events.lock().unwrap().typed_error = Some(error);
        let result = h.worker.resubmit_transaction(h.stored().await).await;
        assert_eq!(result.is_ok(), reprice);
        let events = h.events.lock().unwrap();
        assert_eq!(events.signs.len(), usize::from(reprice));
        if reprice {
            assert_eq!(events.priced_limit, original_limit);
        }
    }
}

/// A gap filler whose bytes match its NOOP fields stays deliverable.
#[tokio::test]
async fn signed_gap_filler_is_sent_as_stored() {
    let mut record = tx(TransactionStatus::Sent);
    let mut data = record.network_data.get_evm_transaction_data().unwrap();
    data.to = Some(data.from.clone());
    data.value = U256::from(0);
    data.data = Some("0x".into());
    let raw = signed_raw(&data, 50);
    data.raw = Some(raw.clone());
    record.network_data = NetworkTransactionData::Evm(data);
    let h = Harness::new(record, false, None).await;
    h.worker.submit_transaction(h.stored().await).await.unwrap();
    assert_eq!(h.events.lock().unwrap().sent, [raw]);
    assert!(h.events.lock().unwrap().signs.is_empty());
}

/// A NOOP never expires. Past the payload cap its rejected reprices stop
/// signing: it resends its saved bytes instead.
#[tokio::test]
async fn noop_past_payload_cap_resends_saved_bytes_without_signing() {
    let cap = 2 * crate::constants::MAXIMUM_TX_PAYLOADS;
    for saved in [cap, cap + 1] {
        let mut record = signed_noop();
        let raw = record
            .network_data
            .get_evm_transaction_data()
            .unwrap()
            .raw
            .unwrap();
        record.hashes = (1..saved).map(|i| format!("P{i}")).collect();
        record.hashes.push("A".into());
        let h = Harness::new(record, true, None).await;
        h.age_payload(30).await; // Arbitrum timer due, net not due.
        h.events.lock().unwrap().typed_error = Some(rpc_error(-32000, "intrinsic gas too low"));
        if saved == cap {
            h.events.lock().unwrap().noop_estimate = Some(Ok(24_680));
        }
        let result = h.worker.resubmit_transaction(h.stored().await).await;
        let after = h.stored().await;
        assert_eq!(after.hashes.len(), cap + 1);
        if saved == cap {
            // The probe is rejected and the job reprices.
            assert!(result.is_ok());
            assert_eq!(h.events.lock().unwrap().signs.len(), 1);
            assert_eq!(h.events.lock().unwrap().sent.len(), 2);
        } else {
            assert!(result.is_err());
            assert!(h.events.lock().unwrap().signs.is_empty());
            assert_eq!(h.events.lock().unwrap().sent, [raw]);
        }
    }

    // Accepted bytes past the cap are resent too: a node may have dropped them.
    let mut record = tx(TransactionStatus::Submitted);
    let mut data = record.network_data.get_evm_transaction_data().unwrap();
    data.to = Some(data.from.clone());
    data.value = U256::from(0);
    data.data = Some("0x".into());
    let raw = signed_raw(&data, 50);
    data.raw = Some(raw.clone());
    record.network_data = NetworkTransactionData::Evm(data);
    record.hashes = (0..=cap).map(|i| format!("P{i}")).collect();
    let h = Harness::new(record, true, None).await;
    let priced = h.stored().await.priced_at.unwrap();
    let sent = chrono::DateTime::parse_from_rfc3339(&priced).unwrap() + Duration::seconds(1);
    h.patch(TransactionUpdateRequest {
        sent_at: Some(sent.to_rfc3339()),
        ..Default::default()
    })
    .await;
    h.age_payload(30).await;
    let result = h.worker.resubmit_transaction(h.stored().await).await;
    assert!(result.is_ok(), "{result:?}");
    assert!(h.events.lock().unwrap().signs.is_empty());
    assert_eq!(h.events.lock().unwrap().sent, [raw]);
}

/// A was accepted, then each Arbitrum reprice was rejected. The reprices keep
/// moving priced_at; recovery still waits only from A's send and finds A.
#[tokio::test]
async fn rejected_reprices_do_not_starve_recovery_of_accepted_payload() {
    let mut record = tx(TransactionStatus::Submitted);
    let mut data = record.network_data.get_evm_transaction_data().unwrap();
    data.hash = Some("H2".into());
    record.network_data = NetworkTransactionData::Evm(data);
    record.hashes = vec!["A".into(), "H1".into(), "H2".into()];
    record.sent_at = Some((Utc::now() - Duration::minutes(5)).to_rfc3339());
    record.priced_at = Some((Utc::now() - Duration::seconds(10)).to_rfc3339());
    let h = Harness::new(record, true, None).await;
    h.events.lock().unwrap().receipt_for = Some("A");
    h.cycle().await;
    let after = h.stored().await;
    assert!(
        matches!(
            after.status,
            TransactionStatus::Mined | TransactionStatus::Confirmed
        ),
        "{:?}",
        after.status
    );
    let data = after.network_data.get_evm_transaction_data().unwrap();
    assert_eq!(data.hash.as_deref(), Some("A"));
}

/// A mined, but the write after its send was lost, so no send was recorded.
/// Rejected reprices of B keep moving priced_at; recovery waits from creation.
#[tokio::test]
async fn rejected_reprices_do_not_starve_recovery_without_recorded_send() {
    let mut record = tx(TransactionStatus::Submitted);
    let mut data = record.network_data.get_evm_transaction_data().unwrap();
    data.hash = Some("B".into());
    record.network_data = NetworkTransactionData::Evm(data);
    record.hashes = vec!["A".into(), "B".into()];
    record.sent_at = None;
    record.created_at = (Utc::now() - Duration::minutes(5)).to_rfc3339();
    record.priced_at = Some((Utc::now() - Duration::seconds(10)).to_rfc3339());
    let h = Harness::new(record, true, None).await;
    h.events.lock().unwrap().receipt_for = Some("A");
    h.cycle().await;
    let after = h.stored().await;
    assert!(
        matches!(
            after.status,
            TransactionStatus::Mined | TransactionStatus::Confirmed
        ),
        "{:?}",
        after.status
    );
    let data = after.network_data.get_evm_transaction_data().unwrap();
    assert_eq!(data.hash.as_deref(), Some("A"));
}

/// An unsent successor at nonce 8, old enough for the Arbitrum chain link.
async fn add_arbitrum_successor(h: &Harness) {
    use crate::repositories::TransactionCounterTrait;
    let mut next = tx(TransactionStatus::Sent);
    next.id = "next".into();
    let mut data = next.network_data.get_evm_transaction_data().unwrap();
    data.nonce = Some(8);
    data.hash = Some("N".into());
    next.network_data = NetworkTransactionData::Evm(data);
    next.hashes = vec!["N".into()];
    h.repo.create(next).await.unwrap();
    h.counter
        .set("relayer", "0x0000000000000000000000000000000000000001", 9)
        .await
        .unwrap();
}

/// Arbitrum: when the write after an accepted send loses to a concurrent write,
/// the successor still gets its delivery job, on the submit and resubmit paths.
#[tokio::test]
async fn arbitrum_post_send_conflict_still_links_successor() {
    for resubmit in [false, true] {
        let mut record = tx(if resubmit {
            TransactionStatus::Submitted
        } else {
            TransactionStatus::Sent
        });
        if resubmit {
            // Accepted long ago: the resubmit reprices.
            record.sent_at = Some((Utc::now() - Duration::minutes(59)).to_rfc3339());
        }
        let h = Harness::new(record, true, None).await;
        add_arbitrum_successor(&h).await;
        h.events.lock().unwrap().fault = Some(("post", false));
        let stored = h.stored().await;
        let result = if resubmit {
            h.worker.resubmit_transaction(stored).await
        } else {
            h.worker.submit_transaction(stored).await
        };
        assert!(
            result.unwrap_err().is_concurrent_update_conflict(),
            "resubmit={resubmit}"
        );
        let events = h.events.lock().unwrap();
        assert_eq!(events.sent.len(), 1, "resubmit={resubmit}");
        assert!(
            matches!(events.jobs.as_slice(), [TransactionCommand::Submit]),
            "resubmit={resubmit}: {:?}",
            events.jobs
        );
        assert_eq!(events.job_tx_ids, ["next"], "resubmit={resubmit}");
    }
}

/// Far beyond the test's runtime, so wall time cannot close the skew.
const SKEW_MS: i64 = 60_000;

fn in_ms(ms: i64) -> String {
    (Utc::now() + Duration::milliseconds(ms)).to_rfc3339()
}

/// Replaces a `Submitted` record whose stored timestamps are `priced_at` and
/// `sent_at`, then runs the queued submit job. Returns the harness.
async fn replace_then_submit(
    priced_at: Option<String>,
    sent_at: Option<String>,
    valid_until: Option<String>,
) -> Harness {
    let mut record = tx(TransactionStatus::Submitted);
    record.priced_at = priced_at;
    record.sent_at = sent_at;
    record.valid_until = valid_until;
    let h = Harness::new(record, false, None).await;
    h.worker
        .replace_transaction(h.stored().await, replacement())
        .await
        .unwrap();
    assert!(
        is_unsent(&h.stored().await).unwrap(),
        "replacement bytes must look unsent"
    );
    h.run_job(TransactionCommand::Submit).await;
    h
}

/// The last send was recorded by an instance whose clock runs a minute fast; the
/// replacement is saved 100 ms later on an accurate one. The replacement is
/// still unsent, and its submit job broadcasts it once.
#[tokio::test]
async fn replace_after_send_from_fast_clock_is_broadcast() {
    let priced = Some((Utc::now() - Duration::minutes(5)).to_rfc3339());
    let h = replace_then_submit(priced, Some(in_ms(SKEW_MS)), None).await;
    assert_eq!(h.events.lock().unwrap().sent, [vec![1]]);
    assert!(!is_unsent(&h.stored().await).unwrap());
}

/// The first replacement of a record from the previous release (no
/// `priced_at`) after a send from a fast clock.
#[tokio::test]
async fn first_replacement_of_base_record_is_broadcast() {
    let h = replace_then_submit(None, Some(in_ms(SKEW_MS)), None).await;
    assert_eq!(h.events.lock().unwrap().sent, [vec![1]]);
}

/// A replacement that expires before its first reprice interval is broadcast
/// by its submit job, not left to become a NOOP unsent.
#[tokio::test]
async fn replacement_near_expiry_is_broadcast_before_noop() {
    let priced = Some((Utc::now() - Duration::minutes(5)).to_rfc3339());
    let valid_until = Some((Utc::now() + Duration::seconds(10)).to_rfc3339());
    let h = replace_then_submit(priced, Some(in_ms(SKEW_MS)), valid_until).await;
    assert_eq!(h.events.lock().unwrap().sent, [vec![1]]);
    let data = h
        .stored()
        .await
        .network_data
        .get_evm_transaction_data()
        .unwrap();
    assert!(!is_noop(&data));
}

/// The reverse skew: the payload was priced by an instance whose clock runs
/// 500 ms fast. After an accepted send it no longer looks unsent, so a
/// duplicate submit job sends nothing.
#[tokio::test]
async fn send_after_price_from_fast_clock_is_recorded_as_sent() {
    let mut record = tx(TransactionStatus::Sent);
    record.priced_at = Some(in_ms(SKEW_MS));
    let h = Harness::new(record, false, None).await;
    h.run_job(TransactionCommand::Submit).await;
    assert!(!is_unsent(&h.stored().await).unwrap());
    h.run_job(TransactionCommand::Submit).await;
    assert_eq!(h.events.lock().unwrap().sent, [vec![0]]);
}

/// A legacy cancel whose resubmit job was lost: the status checker alone
/// gets the NOOP signed, before the price is due, and never sends the
/// transfer's bytes.
#[tokio::test]
async fn legacy_cancel_status_check_queues_noop_signing() {
    let priced = Some((Utc::now() - Duration::seconds(10)).to_rfc3339());
    let sent = Some((Utc::now() - Duration::seconds(5)).to_rfc3339());
    for (status, sent_at) in [
        (TransactionStatus::Sent, None),
        (TransactionStatus::Submitted, sent),
    ] {
        let (record, transfer_raw) = legacy_cancel(status.clone(), priced.clone(), sent_at);
        let h = Harness::new(record, false, None).await;
        h.cycle().await;
        let jobs = h.events.lock().unwrap().jobs.clone();
        assert!(
            matches!(jobs.as_slice(), [TransactionCommand::Resubmit]),
            "{status:?}: {jobs:?}"
        );
        h.run_job(TransactionCommand::Resubmit).await;
        assert_eq!(h.events.lock().unwrap().signs.len(), 1, "{status:?}");
        assert_eq!(h.events.lock().unwrap().sent.len(), 1, "{status:?}");
        assert_only_noop_bytes_sent(&h, &transfer_raw);
    }
}

/// A status check whose job carries the "nonce too low" hint.
fn hinted_context() -> StatusCheckContext {
    use crate::domain::transaction::evm::evm_transaction::TX_NONCE_RECONCILE_TRIGGER;
    let metadata = [(TX_NONCE_RECONCILE_TRIGGER.to_string(), "NonceTooLow".into())];
    StatusCheckContext::default().with_job_metadata(Some(metadata.into_iter().collect()))
}

/// The original mined during the nonce-used wait, then the user canceled. The
/// NOOP's send answers "nonce too low"; the original's receipt ends the record
/// Confirmed, never Failed or Canceled.
#[tokio::test]
async fn cancel_during_nonce_used_wait_ends_by_the_mined_original() {
    let mut record = mined();
    record.status = TransactionStatus::Submitted;
    let metadata = record.metadata.get_or_insert_with(Default::default);
    metadata.nonce_used_seen_at = Some((Utc::now() - Duration::minutes(5)).to_rfc3339());
    metadata.nonce_used_seen_at_block = Some(110);
    let h = Harness::new(record, false, None).await;
    h.events.lock().unwrap().chain_nonce = Some(8);
    h.worker.cancel_transaction(h.stored().await).await.unwrap();
    let canceled = h.stored().await;
    let data = canceled.network_data.get_evm_transaction_data().unwrap();
    assert!(is_noop(&data) && data.raw.is_none());
    assert_eq!(data.hash.as_deref(), Some("A"));

    h.events.lock().unwrap().error = Some("nonce too low");
    h.run_job(TransactionCommand::Resubmit).await;
    assert_eq!(h.stored().await.hashes, ["A", "H1"]);

    h.events.lock().unwrap().receipt_for = Some("A");
    for _ in 0..2 {
        h.worker
            .handle_transaction_status(h.stored().await, Some(hinted_context()))
            .await
            .unwrap();
        let status = h.stored().await.status;
        assert!(!matches!(
            status,
            TransactionStatus::Failed | TransactionStatus::Canceled
        ));
    }
    let stored = h.stored().await;
    assert_eq!(stored.status, TransactionStatus::Confirmed);
    let data = stored.network_data.get_evm_transaction_data().unwrap();
    assert_eq!(data.hash.as_deref(), Some("A"));
    assert_eq!(stored.hashes, ["A", "H1"]);
}

/// Arbitrum: worker 1's send is accepted but its write loses; a duplicate submit
/// job gets "nonce too low". The hinted check records a sighting without a
/// resend or reprice, and the receipt then confirms the record.
#[tokio::test]
async fn second_worker_nonce_too_low_on_arbitrum_never_fails_own_mined_tx() {
    let h = Harness::new(tx(TransactionStatus::Sent), true, None).await;
    add_arbitrum_successor(&h).await;
    h.events.lock().unwrap().fault = Some(("post", false));
    let stale = h.stored().await;
    assert!(h
        .worker
        .submit_transaction(stale)
        .await
        .unwrap_err()
        .is_concurrent_update_conflict());
    h.events.lock().unwrap().status_jobs.clear();
    h.events.lock().unwrap().error = Some("nonce too low");
    h.worker.submit_transaction(h.stored().await).await.unwrap();
    assert_eq!(h.events.lock().unwrap().sent.len(), 2);
    // The second worker's "nonce too low" queues a hinted status job for this
    // transaction; run the check with that job's own metadata.
    let (job_tx, metadata) = h
        .events
        .lock()
        .unwrap()
        .status_jobs
        .pop()
        .expect("status job queued");
    assert_eq!(job_tx, h.stored().await.id);
    assert!(metadata.as_ref().is_some_and(|m| m.contains_key(
        crate::domain::transaction::evm::evm_transaction::TX_NONCE_RECONCILE_TRIGGER
    )));

    h.events.lock().unwrap().chain_nonce = Some(8);
    h.events.lock().unwrap().jobs.clear();
    h.worker
        .handle_transaction_status(
            h.stored().await,
            Some(StatusCheckContext::default().with_job_metadata(metadata)),
        )
        .await
        .unwrap();
    let stored = h.stored().await;
    assert_eq!(stored.status, TransactionStatus::Submitted);
    assert!(stored.metadata.unwrap().nonce_used_seen_at.is_some());
    assert!(h.events.lock().unwrap().jobs.is_empty());

    h.events.lock().unwrap().receipt = true;
    h.cycle().await;
    assert_eq!(h.stored().await.status, TransactionStatus::Confirmed);
    let events = h.events.lock().unwrap();
    assert_eq!(events.sent.len(), 2);
    assert!(events.signs.is_empty());
    assert_eq!(events.job_tx_ids, ["next"]);
}

/// A worker released and sent the bytes, a node accepted them, and the worker
/// died before recording the send. The receipt confirms the record; without
/// one, the stored bytes are sent again and a known answer records the send.
#[tokio::test]
async fn crash_after_accepted_send_is_confirmed_from_submitted_without_sent_at() {
    for mined in [true, false] {
        let h = Harness::new(tx(TransactionStatus::Submitted), false, None).await;
        h.age_payload(30).await;
        h.events.lock().unwrap().receipt = mined;
        h.cycle().await;
        let jobs = h.events.lock().unwrap().jobs.clone();
        if mined {
            assert_eq!(h.stored().await.status, TransactionStatus::Confirmed);
            assert!(jobs.is_empty());
            assert!(h.events.lock().unwrap().sent.is_empty());
            continue;
        }
        assert!(matches!(jobs.as_slice(), [TransactionCommand::Submit]));
        h.events.lock().unwrap().error = Some("already known");
        h.run_job(TransactionCommand::Submit).await;
        let stored = h.stored().await;
        assert!(stored.sent_at.is_some());
        assert_eq!(stored.metadata.unwrap_or_default().accepted_sends, 0);
        assert_eq!(h.events.lock().unwrap().sent.len(), 1);
    }
}

/// The breaker turns an accepted Submitted record into a NOOP during a receipt
/// outage, but the original mined. The NOOP gets "nonce too low", and the
/// original's receipt ends the record Confirmed.
#[tokio::test]
async fn breaker_noop_of_accepted_submitted_ends_by_the_mined_original() {
    let mut record = mined();
    record.status = TransactionStatus::Submitted;
    let h = Harness::new(record, false, None).await;
    h.events.lock().unwrap().receipt_error = true;
    h.worker
        .handle_transaction_status(h.stored().await, Some(breaker_context(25, 25)))
        .await
        .unwrap();
    let data = h
        .stored()
        .await
        .network_data
        .get_evm_transaction_data()
        .unwrap();
    assert!(is_noop(&data));
    assert!(matches!(
        h.events.lock().unwrap().jobs.as_slice(),
        [TransactionCommand::Resubmit]
    ));

    {
        let mut events = h.events.lock().unwrap();
        events.receipt_error = false;
        events.error = Some("nonce too low");
        events.chain_nonce = Some(8);
        events.receipt_for = Some("A");
    }
    h.run_job(TransactionCommand::Resubmit).await;
    for _ in 0..2 {
        h.worker
            .handle_transaction_status(h.stored().await, Some(hinted_context()))
            .await
            .unwrap();
        let status = h.stored().await.status;
        assert!(!matches!(
            status,
            TransactionStatus::Failed | TransactionStatus::Canceled
        ));
    }
    let stored = h.stored().await;
    assert_eq!(stored.status, TransactionStatus::Confirmed);
    let data = stored.network_data.get_evm_transaction_data().unwrap();
    assert_eq!(data.hash.as_deref(), Some("A"));
    assert_eq!(stored.hashes, ["A", "H1"]);
}

/// Arbitrum: the record at nonce 7 is canceled while Pending with its nonce
/// stored. The cancel queues the gap fill, and the successor at nonce 8 waits
/// for it instead of sending into the gap.
#[tokio::test]
async fn successor_above_a_canceled_pending_nonce_waits_for_the_gap_fill() {
    let h = Harness::new(tx(TransactionStatus::Pending), true, None).await;
    add_arbitrum_successor(&h).await;
    let next = h.repo.get_by_id("next".into()).await.unwrap();
    h.repo
        .partial_update_if_version(
            next.id,
            next.version,
            TransactionUpdateRequest {
                priced_at: Some((Utc::now() - Duration::seconds(30)).to_rfc3339()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    h.worker.cancel_transaction(h.stored().await).await.unwrap();
    assert_eq!(h.stored().await.status, TransactionStatus::Canceled);
    assert_eq!(h.events.lock().unwrap().health, 1);

    let check_next = || async {
        h.events.lock().unwrap().jobs.clear();
        let next = h.repo.get_by_id("next".into()).await.unwrap();
        h.worker
            .handle_transaction_status(next, None)
            .await
            .unwrap();
        h.events.lock().unwrap().jobs.clone()
    };
    assert!(check_next().await.is_empty());
    assert!(h.events.lock().unwrap().sent.is_empty());

    h.events.lock().unwrap().chain_nonce = Some(8);
    // The Arbitrum price timer (20 s) is due, so delivery is a resubmit.
    assert!(matches!(
        check_next().await.as_slice(),
        [TransactionCommand::Resubmit]
    ));
    assert_eq!(h.events.lock().unwrap().job_tx_ids, ["next"]);
}

/// The release write applied but its reply was lost; the redelivered submit job
/// sends the stored bytes once.
#[tokio::test]
async fn lost_release_reply_with_redelivered_job_sends_stored_bytes_once() {
    let h = Harness::new(tx(TransactionStatus::Sent), false, None).await;
    h.events.lock().unwrap().fault = Some(("release", true));
    assert!(h
        .worker
        .submit_transaction(h.stored().await)
        .await
        .unwrap_err()
        .is_concurrent_update_conflict());
    assert!(h.events.lock().unwrap().sent.is_empty());
    h.run_job(TransactionCommand::Submit).await;
    let stored = h.stored().await;
    assert_eq!(h.events.lock().unwrap().sent, [vec![0]]);
    assert_eq!(stored.hashes, ["A"]);
    assert_eq!(stored.status, TransactionStatus::Submitted);
    assert!(stored.sent_at.is_some());
    assert!(h.events.lock().unwrap().signs.is_empty());
}

fn arbitrum_one(status: TransactionStatus, noop: bool) -> TransactionRepoModel {
    let mut record = if noop {
        signed_noop()
    } else {
        tx(status.clone())
    };
    record.status = status;
    let mut data = record.network_data.get_evm_transaction_data().unwrap();
    data.chain_id = 42161;
    if noop {
        record.noop_count = Some(1);
        data.raw = Some(signed_raw(&data, 50));
    }
    record.network_data = NetworkTransactionData::Evm(data);
    record
}

#[test]
fn intrinsic_gas_rejection_requires_a_definite_rpc_code() {
    use super::super::is_intrinsic_gas_rejection;
    let reason = "intrinsic gas too low";
    assert!(is_intrinsic_gas_rejection(&rpc_error(-32003, reason)));
    assert!(!is_intrinsic_gas_rejection(&rpc_error(-32603, reason)));
    assert!(!is_intrinsic_gas_rejection(&ProviderError::Other(
        reason.into()
    )));
}

#[test]
fn legacy_low_gas_hold_only_applies_to_sendable_states() {
    use super::super::receipt_only;
    let mut record = arbitrum_one(TransactionStatus::Pending, true);
    let mut data = record.network_data.get_evm_transaction_data().unwrap();
    data.gas_limit = Some(21_000);
    record.network_data = NetworkTransactionData::Evm(data.clone());
    record.sent_at = record.priced_at.clone();
    for (status, held) in [
        (TransactionStatus::Pending, false),
        (TransactionStatus::Sent, true),
        (TransactionStatus::Submitted, true),
        (TransactionStatus::Mined, false),
    ] {
        record.status = status;
        assert_eq!(receipt_only(&record, &data), held, "{:?}", record.status);
    }
}

#[tokio::test]
async fn arbitrum_one_missing_nonce_blocks_signed_payload() {
    let mut record = arbitrum_one(TransactionStatus::Sent, false);
    let mut data = record.network_data.get_evm_transaction_data().unwrap();
    data.nonce = None;
    record.network_data = NetworkTransactionData::Evm(data);
    let h = Harness::new(record, true, None).await;
    let before = h.stored().await;
    let result = h.worker.submit_transaction(before.clone()).await;
    assert!(
        matches!(result, Err(crate::models::TransactionError::UnexpectedError(msg)) if msg == "Missing nonce for signed Arbitrum transaction")
    );
    assert_eq!(h.stored().await.version, before.version);
    let events = h.events.lock().unwrap();
    assert!(events.sent.is_empty() && events.signs.is_empty());
}

#[tokio::test]
async fn arbitrum_one_reprice_below_base_fee_keeps_saved_payload() {
    let h = Harness::new(arbitrum_one(TransactionStatus::Sent, false), true, None).await;
    h.events.lock().unwrap().base_fee = Some(40_000_000_000);
    let before = h.stored().await;
    h.worker.resubmit_transaction(before.clone()).await.unwrap();
    assert_eq!(h.stored().await.version, before.version);
    let events = h.events.lock().unwrap();
    assert_eq!(events.priced_limit, Some(21_000));
    assert!(events.sent.is_empty() && events.signs.is_empty());
}

#[tokio::test]
async fn signed_noop_without_fresh_estimate_cannot_lower_gas_to_fit_balance() {
    let h = Harness::new(signed_noop(), true, None).await;
    h.age_payload(30).await;
    {
        let mut events = h.events.lock().unwrap();
        events.typed_error = Some(rpc_error(-32000, "transaction underpriced"));
        events.low_balance = true;
    }
    let before = h.stored().await;
    let result = h.worker.resubmit_transaction(before.clone()).await;
    assert!(matches!(
        result,
        Err(crate::models::TransactionError::InsufficientBalance(_))
    ));
    assert_eq!(h.stored().await.hashes, before.hashes);
    let events = h.events.lock().unwrap();
    assert_eq!(events.priced_limit, Some(24_680));
    assert_eq!(events.sent.len(), 1, "only the stored payload probe");
    assert!(events.signs.is_empty());
}

#[tokio::test]
async fn arbitrum_one_rejected_transfer_stays_held_until_receipt() {
    let h = Harness::new(arbitrum_one(TransactionStatus::Sent, false), true, None).await;
    h.events.lock().unwrap().typed_error = Some(rpc_error(-32000, "intrinsic gas too low"));
    h.run_job(TransactionCommand::Submit).await;
    let held = h.stored().await;
    assert_eq!(
        held.status_reason.as_deref(),
        Some(super::super::INTRINSIC_GAS_HOLD)
    );
    assert!(held.sent_at.is_none());
    h.cycle().await;
    h.run_job(TransactionCommand::Submit).await;
    h.run_job(TransactionCommand::Resubmit).await;
    assert!(h.worker.cancel_transaction(held.clone()).await.is_err());
    assert!(h
        .worker
        .replace_transaction(held, replacement())
        .await
        .is_err());
    {
        let mut events = h.events.lock().unwrap();
        assert_eq!(events.sent.len(), 1);
        assert!(events.signs.is_empty() && events.jobs.is_empty());
        events.receipt = true;
    }
    h.cycle().await;
    assert_eq!(h.stored().await.status, TransactionStatus::Confirmed);
}

#[tokio::test]
async fn arbitrum_one_legacy_records_never_replay() {
    let legacy = arbitrum_one(TransactionStatus::Submitted, false);
    let mut low = arbitrum_one(TransactionStatus::Sent, true);
    if let NetworkTransactionData::Evm(ref mut data) = low.network_data {
        data.gas_limit = Some(21_000);
        data.raw = Some(signed_raw(data, 50));
    }
    for record in [legacy, low] {
        let h = Harness::new(record, true, None).await;
        h.cycle().await;
        h.run_job(TransactionCommand::Resubmit).await;
        h.run_job(TransactionCommand::Submit).await;
        let events = h.events.lock().unwrap();
        assert!(events.signs.is_empty() && events.sent.is_empty() && events.jobs.is_empty());
    }
}

#[tokio::test]
async fn nonce_errors_do_not_grant_a_second_arbitrum_noop_refresh() {
    for message in ["nonce too high", "nonce too low"] {
        let h = Harness::new(arbitrum_one(TransactionStatus::Sent, true), true, None).await;
        h.events.lock().unwrap().typed_error = Some(rpc_error(-32000, "intrinsic gas too low"));
        h.run_job(TransactionCommand::Submit).await;
        {
            let mut events = h.events.lock().unwrap();
            events.noop_estimate = Some(Ok(28_000));
            events.error = Some("nonce too high");
        }
        h.run_job(TransactionCommand::Resubmit).await;
        assert_eq!(
            h.stored().await.status_reason.as_deref(),
            Some(super::super::NOOP_REFRESHED)
        );
        h.events.lock().unwrap().error = Some(message);
        h.run_job(TransactionCommand::Submit).await;
        let stored = h.stored().await;
        assert_eq!(
            stored.status_reason.as_deref(),
            Some(super::super::NOOP_REFRESHED)
        );
        assert_eq!(
            stored.metadata.unwrap().nonce_too_high_retries,
            if message == "nonce too high" { 2 } else { 1 }
        );
        h.events.lock().unwrap().typed_error = Some(rpc_error(-32000, "intrinsic gas too low"));
        h.run_job(TransactionCommand::Submit).await;
        assert_eq!(
            h.stored().await.status_reason.as_deref(),
            Some(super::super::INTRINSIC_GAS_HOLD)
        );
        h.run_job(TransactionCommand::Resubmit).await;
        let events = h.events.lock().unwrap();
        assert_eq!(events.signs.len(), 1);
        assert_eq!(events.sent.len(), 4);
    }
}

#[tokio::test]
async fn arbitrum_one_refresh_is_bounded_across_jobs_and_tracks_old_hashes() {
    let h = Harness::new(arbitrum_one(TransactionStatus::Sent, true), true, None).await;
    h.events.lock().unwrap().typed_error =
        Some(rpc_error(-32003, "intrinsic gas too low: minimum 28000"));
    h.run_job(TransactionCommand::Submit).await;
    h.cycle().await;
    assert!(matches!(
        h.events.lock().unwrap().jobs.as_slice(),
        [TransactionCommand::Resubmit]
    ));
    h.run_job(TransactionCommand::Submit).await;
    h.events.lock().unwrap().noop_estimate = Some(Err(ProviderError::Timeout));
    assert!(h
        .worker
        .resubmit_transaction(h.stored().await)
        .await
        .is_err());
    {
        let mut e = h.events.lock().unwrap();
        assert_eq!(e.sent.len(), 1);
        assert!(e.signs.is_empty());
        e.noop_estimate = Some(Ok(28_000));
        e.typed_error = Some(rpc_error(-32000, "intrinsic gas too low"));
    }
    h.run_job(TransactionCommand::Resubmit).await;
    let held = h.stored().await;
    assert_eq!(held.hashes, ["A", "H1"]);
    assert_eq!(
        held.network_data
            .get_evm_transaction_data()
            .unwrap()
            .gas_limit,
        Some(30_800)
    );
    assert_eq!(
        held.status_reason.as_deref(),
        Some(super::super::INTRINSIC_GAS_HOLD)
    );
    h.run_job(TransactionCommand::Resubmit).await;
    {
        let mut e = h.events.lock().unwrap();
        assert_eq!(e.sent.len(), 2);
        assert_eq!(e.signs.len(), 1);
        e.receipt_for = Some("A");
    }
    h.cycle().await;
    assert_eq!(
        h.stored()
            .await
            .network_data
            .get_evm_transaction_data()
            .unwrap()
            .hash
            .as_deref(),
        Some("A")
    );
}

#[tokio::test]
async fn arbitrum_one_transport_error_keeps_saved_bytes_deliverable() {
    let h = Harness::new(arbitrum_one(TransactionStatus::Sent, false), true, None).await;
    h.events.lock().unwrap().typed_error = Some(rpc_error(-32603, "intrinsic gas too low"));
    assert!(h.worker.submit_transaction(h.stored().await).await.is_err());
    assert!(h.stored().await.status_reason.is_none());
    h.run_job(TransactionCommand::Submit).await;
    assert!(h.stored().await.sent_at.is_some());
    let e = h.events.lock().unwrap();
    assert_eq!(e.sent.len(), 2);
    assert!(e.signs.is_empty());
}

#[tokio::test]
async fn arbitrum_one_worker_only_sends_the_head_nonce() {
    for head in [6, 8] {
        let h = Harness::new(arbitrum_one(TransactionStatus::Sent, false), true, None).await;
        h.events.lock().unwrap().chain_nonce = Some(head);
        h.run_job(TransactionCommand::Submit).await;
        h.run_job(TransactionCommand::Resubmit).await;
        let e = h.events.lock().unwrap();
        assert!(e.sent.is_empty() && e.signs.is_empty());
        assert_eq!(!e.status_jobs.is_empty(), head == 8);
    }
}

fn unprepared_arbitrum_transfer() -> TransactionRepoModel {
    let mut record = arbitrum_one(TransactionStatus::Pending, false);
    let mut data = record.network_data.get_evm_transaction_data().unwrap();
    data.nonce = None;
    data.raw = None;
    data.hash = None;
    record.network_data = NetworkTransactionData::Evm(data);
    record.hashes.clear();
    record.priced_at = None;
    record
}

#[tokio::test]
async fn arbitrum_presign_retry_refreshes_only_speed_quotes_at_the_reserved_nonce() {
    use crate::{
        domain::evm::PriceCalculator,
        models::EvmNetwork,
        services::evm_gas_price::{GasPrices, MockEvmGasPriceServiceTrait, SpeedPrices},
    };
    for (legacy, speed) in [(false, true), (true, true), (false, false), (true, false)] {
        // Recreate the durable Pending record left by a failed signing attempt.
        let mut record = unprepared_arbitrum_transfer();
        record.priced_at = Some(Utc::now().to_rfc3339());
        let mut data = record.network_data.get_evm_transaction_data().unwrap();
        data.nonce = Some(7);
        data.speed = Some(Speed::Fast);
        data.gas_price = legacy.then_some(30);
        data.max_fee_per_gas = (!legacy).then_some(30);
        data.max_priority_fee_per_gas = (!legacy).then_some(1);
        record.network_data = NetworkTransactionData::Evm(data);

        let mut gas = MockEvmGasPriceServiceTrait::new();
        gas.expect_network()
            .return_const(EvmNetwork::try_from(create_test_no_mempool_network_model()).unwrap());
        gas.expect_get_prices_from_json_rpc()
            .times(usize::from(speed && !legacy))
            .returning(|| {
                Box::pin(async {
                    Ok(GasPrices {
                        base_fee_per_gas: 40,
                        max_priority_fee_per_gas: SpeedPrices {
                            fast: 1,
                            ..Default::default()
                        },
                        ..Default::default()
                    })
                })
            });
        gas.expect_get_legacy_prices_from_json_rpc()
            .times(usize::from(speed && legacy))
            .returning(|| {
                Box::pin(async {
                    Ok(SpeedPrices {
                        fast: 50,
                        ..Default::default()
                    })
                })
            });
        let calculator = Arc::new(PriceCalculator::new(gas, None));
        let mut calc = MockPriceCalculatorTrait::new();
        calc.expect_get_transaction_price_params()
            .returning(move |data, relayer| {
                let calculator = calculator.clone();
                let data = data.clone();
                let relayer = relayer.clone();
                Box::pin(async move {
                    calculator
                        .get_transaction_price_params(&data, &relayer)
                        .await
                })
            });
        let policy = RelayerEvmPolicy {
            gas_price_cap: Some(100),
            eip1559_pricing: Some(!legacy),
            ..Default::default()
        };
        let h = Harness::with_pricing(record, true, None, policy, Some(calc), Arc::new(InMemoryTransactionRepository::new())).await;
        if !speed {
            // A replacement may switch from speed pricing to an explicit fee.
            // Its new limit, not the old 21,000, determines affordability.
            let explicit = || {
                NetworkTransactionRequest::Evm(EvmTransactionRequest {
                    to: Some("0x0000000000000000000000000000000000000003".into()),
                    gas_limit: Some(35_000),
                    gas_price: legacy.then_some(30),
                    max_fee_per_gas: (!legacy).then_some(30),
                    max_priority_fee_per_gas: (!legacy).then_some(1),
                    ..Default::default()
                })
            };
            h.events.lock().unwrap().gas_budget = Some(30 * 21_000);
            let err = h
                .worker
                .replace_transaction(h.stored().await, explicit())
                .await
                .unwrap_err();
            assert!(matches!(
                err,
                crate::models::TransactionError::InsufficientBalance(_)
            ));
            h.events.lock().unwrap().gas_budget = None;
            let replaced = h
                .worker
                .replace_transaction(h.stored().await, explicit())
                .await
                .unwrap();
            let explicit_data = replaced.network_data.get_evm_transaction_data().unwrap();
            assert!(explicit_data.speed.is_none());
            assert_eq!(explicit_data.gas_limit, Some(35_000));
        }
        h.events.lock().unwrap().base_fee = Some(40);
        let result = h
            .worker
            .prepare_transaction(h.stored().await)
            .await
            .unwrap();
        let priced = result.network_data.get_evm_transaction_data().unwrap();
        assert_eq!(priced.nonce, Some(7));
        assert_eq!(h.events.lock().unwrap().signs.len(), usize::from(speed));
        if speed {
            assert_eq!(result.status, TransactionStatus::Sent);
            assert_eq!(
                priced.gas_price.or(priced.max_fee_per_gas),
                Some(if legacy { 50 } else { 100 })
            );
        } else {
            assert_eq!(result.status, TransactionStatus::Pending);
            assert_eq!(priced.gas_price.or(priced.max_fee_per_gas), Some(30));
        }
    }
}

#[tokio::test]
async fn later_request_rechecks_a_failed_arbitrum_gap_filler_after_funding() {
    use crate::repositories::TransactionCounterTrait;
    let mut filler = arbitrum_one(TransactionStatus::Pending, true);
    filler.relayer_id = "refunded-gap".into();
    if let NetworkTransactionData::Evm(data) = &mut filler.network_data {
        data.raw = None;
        data.hash = None;
    }
    filler.hashes.clear();
    let h = Harness::new(filler, true, None).await;
    let relayer = h.worker.relayer();
    h.counter
        .set(&relayer.id, &relayer.address, 8)
        .await
        .unwrap();
    {
        let mut events = h.events.lock().unwrap();
        events.low_balance = true;
        events.noop_estimate = Some(Ok(32_000));
    }
    let failed = h
        .worker
        .prepare_transaction(h.stored().await)
        .await
        .unwrap();
    assert_eq!(failed.status, TransactionStatus::Failed);
    // Do not create an immediate loop while the account is empty.
    assert_eq!(h.events.lock().unwrap().health, 0);
    h.events.lock().unwrap().low_balance = false;
    let mut request = unprepared_arbitrum_transfer();
    request.id = "next".into();
    request.relayer_id = relayer.id.clone();
    let request = h.repo.create(request).await.unwrap();
    for _ in 0..2 {
        let pending = h.worker.prepare_transaction(request.clone()).await.unwrap();
        assert_eq!(pending.status, TransactionStatus::Pending);
    }
    assert_eq!(
        h.counter.get(&relayer.id, &relayer.address).await.unwrap(),
        Some(8)
    );
    let events = h.events.lock().unwrap();
    assert_eq!(events.health, 1);
    assert_eq!(events.last_health_hint, None);
    assert!(events.signs.is_empty() && events.sent.is_empty());
}

#[tokio::test]
async fn arbitrum_cancel_estimate_failure_preserves_original_for_retry() {
    let h = Harness::new(arbitrum_one(TransactionStatus::Sent, false), true, None).await;
    let before = h.stored().await;
    h.events.lock().unwrap().noop_estimate = Some(Err(ProviderError::Other("timeout".into())));
    assert!(h.worker.cancel_transaction(before.clone()).await.is_err());
    let after = h.stored().await;
    assert_eq!(after.version, before.version);
    let data = after.network_data.get_evm_transaction_data().unwrap();
    assert_eq!(
        data.raw,
        before.network_data.get_evm_transaction_data().unwrap().raw
    );
    assert_eq!(data.nonce, Some(7));
    assert!(!is_noop(&data));
    assert!(h.events.lock().unwrap().jobs.is_empty());
    h.events.lock().unwrap().noop_estimate = Some(Ok(35_000));
    h.worker.cancel_transaction(after).await.unwrap();
    let data = h
        .stored()
        .await
        .network_data
        .get_evm_transaction_data()
        .unwrap();
    assert!(is_noop(&data) && data.raw.is_none());
    assert_eq!(data.nonce, Some(7));
}

#[tokio::test]
async fn arbitrum_presign_store_error_requests_reconciliation_without_rewinding() {
    use crate::repositories::TransactionCounterTrait;
    for applied in [false, true] {
        let h = Harness::new(unprepared_arbitrum_transfer(), true, None).await;
        h.events.lock().unwrap().fault = Some(("presign", applied));
        let error = h
            .worker
            .prepare_transaction(h.stored().await)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("presign interrupted"));
        let saved = h
            .stored()
            .await
            .network_data
            .get_evm_transaction_data()
            .unwrap();
        assert_eq!(saved.nonce, applied.then_some(7));
        assert_eq!(
            h.counter
                .get("relayer", &h.worker.relayer().address)
                .await
                .unwrap(),
            Some(8)
        );
        let events = h.events.lock().unwrap();
        assert_eq!(events.last_health_hint, None);
        assert_eq!(events.health, 1);
        assert!(events.signs.is_empty() && events.sent.is_empty());
    }
}

#[tokio::test]
async fn blocked_head_retries_a_failed_health_enqueue_immediately() {
    use crate::repositories::TransactionCounterTrait;
    let mut request = unprepared_arbitrum_transfer();
    request.relayer_id = "health-enqueue-outage".into();
    let h = Harness::new(request, true, None).await;
    let relayer = h.worker.relayer();
    h.counter
        .set(&relayer.id, &relayer.address, 8)
        .await
        .unwrap();
    h.events.lock().unwrap().fail_health = true;
    let err = h
        .worker
        .prepare_transaction(h.stored().await)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("health unavailable"));
    h.events.lock().unwrap().fail_health = false;
    h.worker
        .prepare_transaction(h.stored().await)
        .await
        .unwrap();
    let events = h.events.lock().unwrap();
    assert_eq!(events.health, 1);
    assert_eq!(events.last_health_hint, None);
    assert!(events.signs.is_empty() && events.sent.is_empty());
}

#[tokio::test]
async fn arbitrum_blocked_head_only_requests_recovery_without_a_live_owner() {
    use crate::repositories::TransactionCounterTrait;
    for owner in [
        None,
        Some(TransactionStatus::Submitted),
        Some(TransactionStatus::Failed),
    ] {
        let mut request = unprepared_arbitrum_transfer();
        // Isolate the per-relayer health debounce across cases.
        request.relayer_id = format!("blocked-head-{owner:?}");
        let h = Harness::new(request, true, None).await;
        let relayer = h.worker.relayer();
        h.counter
            .set(&relayer.id, &relayer.address, 8)
            .await
            .unwrap();
        if let Some(status) = owner.clone() {
            let mut other = arbitrum_one(status, false);
            other.relayer_id = relayer.id.clone();
            other.id = "owner".into();
            h.repo.create(other).await.unwrap();
        }
        for _ in 0..2 {
            let pending = h
                .worker
                .prepare_transaction(h.stored().await)
                .await
                .unwrap();
            assert_eq!(pending.status, TransactionStatus::Pending);
        }
        let events = h.events.lock().unwrap();
        assert_eq!(
            events.health,
            usize::from(owner != Some(TransactionStatus::Submitted))
        );
        assert!(events.signs.is_empty() && events.sent.is_empty());
    }
}

#[tokio::test]
async fn arbitrum_one_check_fee_and_backlog_before_allocating() {
    use crate::repositories::TransactionCounterTrait;
    for (base_fee, next, expected) in [
        (40_000_000_000, 7, TransactionStatus::Failed),
        (1, 8, TransactionStatus::Pending),
    ] {
        let h = Harness::new(unprepared_arbitrum_transfer(), true, None).await;
        let address = &h.worker.relayer().address;
        h.counter.set("relayer", address, next).await.unwrap();
        h.events.lock().unwrap().base_fee = Some(base_fee);
        let after = h
            .worker
            .prepare_transaction(h.stored().await)
            .await
            .unwrap();
        assert_eq!(after.status, expected);
        assert_eq!(h.counter.get("relayer", address).await.unwrap(), Some(next));
        assert!(h.events.lock().unwrap().signs.is_empty());
    }
}

#[tokio::test]
async fn arbitrum_one_gap_filler_refreshes_before_signing() {
    let mut record = arbitrum_one(TransactionStatus::Pending, true);
    if let NetworkTransactionData::Evm(ref mut data) = record.network_data {
        data.gas_limit = Some(21_000);
        data.raw = None;
        data.hash = None;
    }
    let h = Harness::new(record, true, None).await;
    h.events.lock().unwrap().noop_estimate = Some(Ok(32_000));
    let prepared = h
        .worker
        .prepare_transaction(h.stored().await)
        .await
        .unwrap();
    let data = prepared.network_data.get_evm_transaction_data().unwrap();
    assert_eq!(data.gas_limit, Some(35_200));
    assert_eq!(data.nonce, Some(7));
    assert_eq!(h.events.lock().unwrap().signs, [signed_raw(&data, 1)]);
}

#[tokio::test]
async fn arbitrum_one_probe_refreshes_once_and_keeps_the_nonce() {
    let h = Harness::new(arbitrum_one(TransactionStatus::Sent, true), true, None).await;
    h.age_payload(30).await;
    {
        let mut e = h.events.lock().unwrap();
        e.typed_error = Some(rpc_error(-32000, "intrinsic gas too low"));
        e.noop_estimate = Some(Ok(28_000));
    }
    h.run_job(TransactionCommand::Resubmit).await;
    let result = h.stored().await;
    let data = result.network_data.get_evm_transaction_data().unwrap();
    assert_eq!(result.hashes, ["A", "H1"]);
    assert_eq!(data.nonce, Some(7));
    assert_eq!(data.gas_limit, Some(30_800));
    assert!(result.sent_at.is_some());
    assert_eq!(h.events.lock().unwrap().sent.len(), 2);
}

/// Exercise conversion and the queued worker separately, as they run in production.
#[tokio::test]
async fn converted_noop_rechecks_affordability_before_signing() {
    for (chain, cancel) in [(42161, true), (42161, false), (42170, true)] {
        let mut record = arbitrum_one(TransactionStatus::Sent, false);
        if let NetworkTransactionData::Evm(ref mut data) = record.network_data {
            data.chain_id = chain;
        }
        if !cancel {
            record.valid_until = Some((Utc::now() - Duration::seconds(1)).to_rfc3339());
        }
        let h = Harness::new(record, true, None).await;
        h.events.lock().unwrap().noop_estimate = Some(Ok(35_000));
        if cancel {
            h.worker.cancel_transaction(h.stored().await).await.unwrap();
        } else {
            h.cycle().await;
        }
        let before = h.stored().await;
        let unsigned = before.network_data.get_evm_transaction_data().unwrap();
        assert_eq!(unsigned.gas_limit, Some(38_500));
        assert!(unsigned.raw.is_none());
        {
            let mut events = h.events.lock().unwrap();
            assert!(matches!(
                events.jobs.as_slice(),
                [TransactionCommand::Resubmit]
            ));
            events.gas_budget = Some(36_000);
            events.noop_estimate = Some(Ok(35_500));
        }
        h.run_job(TransactionCommand::Resubmit).await;
        let after = h.stored().await;
        let data = after.network_data.get_evm_transaction_data().unwrap();
        assert_eq!(data.gas_limit, Some(35_500));
        assert_eq!(data.nonce, Some(7));
        assert_eq!(after.hashes, ["A", "H1"]);
        let events = h.events.lock().unwrap();
        let buffered = if chain == 42161 { 39_050 } else { 38_500 };
        assert_eq!(events.quoted_limits, [buffered, 35_500]);
        assert_eq!(events.sent, [signed_raw(&data, 1)]);
    }
}

#[tokio::test]
async fn unsigned_noop_still_requires_balance_and_reserve() {
    let h = Harness::new(arbitrum_one(TransactionStatus::Sent, false), true, None).await;
    h.events.lock().unwrap().noop_estimate = Some(Ok(35_000));
    h.worker.cancel_transaction(h.stored().await).await.unwrap();
    {
        let mut events = h.events.lock().unwrap();
        events.gas_budget = Some(35_000);
        events.noop_estimate = Some(Ok(35_000));
    }
    let before = h.stored().await;
    assert!(h.worker.resubmit_transaction(before.clone()).await.is_err());
    assert_eq!(h.stored().await.hashes, before.hashes);
    let e = h.events.lock().unwrap();
    assert_eq!(e.quoted_limits, [38_500, 35_000]);
    assert!(e.sent.is_empty() && e.signs.is_empty());
}

#[tokio::test]
async fn rejected_noop_can_only_fall_back_above_the_rejected_limit() {
    for (estimate, affordable) in [(24_680, false), (25_000, true)] {
        let h = Harness::new(arbitrum_one(TransactionStatus::Sent, true), true, None).await;
        h.age_payload(30).await;
        {
            let mut e = h.events.lock().unwrap();
            e.typed_error = Some(rpc_error(-32000, "intrinsic gas too low"));
            e.noop_estimate = Some(Ok(estimate));
            e.gas_budget = Some(26_000);
        }
        let result = h.worker.resubmit_transaction(h.stored().await).await;
        assert_eq!(result.is_ok(), affordable);
        let e = h.events.lock().unwrap();
        if affordable {
            assert_eq!(e.quoted_limits, [27_500, 25_000]);
            assert_eq!(e.signs.len(), 1);
        } else {
            assert_eq!(e.quoted_limits, [27_148]);
            assert!(e.signs.is_empty());
        }
    }
}

#[tokio::test]
async fn versioned_user_self_transfer_is_not_a_legacy_gap_filler() {
    let mut record = arbitrum_one(TransactionStatus::Sent, true);
    record.noop_count = None;
    if let NetworkTransactionData::Evm(ref mut data) = record.network_data {
        data.gas_limit = Some(21_000);
        data.raw = Some(signed_raw(data, 50));
    }
    let h = Harness::new(record, true, None).await;
    h.age_payload(10).await; // Versioned write, unlike an imported legacy record.
    h.run_job(TransactionCommand::Submit).await;
    let events = h.events.lock().unwrap();
    assert!(events.signs.is_empty());
    assert_eq!(events.sent.len(), 1);
}
