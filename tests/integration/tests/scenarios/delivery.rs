//! Accepted transactions reach the chain, once each, with an honest status.

use crate::integration::common::{
    client::expect_status,
    scenario::{eventually, fresh_address, transfer, RelayerOptions, Scenario, SETTLE},
};
use futures::future::join_all;
use reqwest::StatusCode;
use serde_json::json;
use serial_test::serial;
use std::collections::BTreeSet;

const COUNTER: &str = include_str!("../../contracts/Counter.runtime.hex");
/// Runtime bytecode that reverts on every call: PUSH1 0, PUSH1 0, REVERT.
const ALWAYS_REVERTS: &str = "0x60006000fd";

#[tokio::test]
#[serial]
async fn concurrent_transactions_all_land_with_gapless_nonces() {
    const COUNT: u64 = 20;
    let Some(s) = Scenario::local().await else {
        return;
    };
    let relayer = s.relayer().await;
    let recipient = fresh_address();

    // Distinct amounts, so the total is only right if every one landed once.
    let sent = join_all((1..=COUNT).map(|wei| relayer.send(transfer(&recipient, wei)))).await;
    let mut nonces = BTreeSet::new();
    for tx in &sent {
        let tx = relayer.wait_for(&tx.id, "confirmed", SETTLE).await;
        nonces.insert(tx.nonce.expect("confirmed transaction has a nonce"));
    }

    assert_eq!(
        nonces,
        (0..COUNT).collect(),
        "nonces must be unique, no gaps"
    );
    s.assert_received(&recipient, (1..=COUNT).sum()).await;
    assert_eq!(s.anvil.mined_nonce(&relayer.address).await.unwrap(), COUNT);
    relayer.cleanup().await;
}

#[tokio::test]
#[serial]
async fn confirmed_transaction_matches_the_chain() {
    let Some(s) = Scenario::local().await else {
        return;
    };
    let relayer = s.relayer().await;
    let recipient = fresh_address();

    let sent = relayer.send(transfer(&recipient, 7)).await;
    let tx = relayer.wait_for(&sent.id, "confirmed", SETTLE).await;

    let hash = tx
        .hash
        .as_deref()
        .expect("confirmed transaction has a hash");
    let receipt = s.anvil.receipt(hash).await.unwrap().expect("receipt");
    assert_eq!(receipt["status"], "0x1");
    assert_eq!(
        receipt["from"].as_str().unwrap().to_lowercase(),
        relayer.address.to_lowercase()
    );
    assert!(tx.sent_at.is_some() && tx.confirmed_at.is_some(), "{tx:?}");
    s.assert_received(&recipient, 7).await;

    // The same record is served by nonce and in the list.
    let by_nonce = s
        .client
        .get_transaction_by_nonce(&relayer.id, tx.nonce.expect("nonce"))
        .await
        .unwrap();
    assert_eq!(by_nonce.id, tx.id);
    let listed = s
        .client
        .list_relayer_transactions(&relayer.id, 1, 10)
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, tx.id);
    relayer.cleanup().await;
}

#[tokio::test]
#[serial]
async fn contract_call_changes_contract_state() {
    let Some(s) = Scenario::local().await else {
        return;
    };
    let relayer = s.relayer().await;
    let counter = fresh_address();
    s.anvil.set_code(&counter, COUNTER.trim()).await.unwrap();

    // No gas limit, so the relayer has to estimate it.
    let set_number_to_42 = format!("0x3fb5c1cb{:064x}", 42);
    let sent = relayer
        .send(json!({ "to": counter, "value": 0, "data": set_number_to_42, "speed": "fast" }))
        .await;
    relayer.wait_for(&sent.id, "confirmed", SETTLE).await;

    let number = s.anvil.call(&counter, "0x8381f58a").await.unwrap();
    assert_eq!(number, format!("0x{:064x}", 42));
    relayer.cleanup().await;
}

#[tokio::test]
#[serial]
async fn reverted_transaction_is_reported_as_failed() {
    let Some(s) = Scenario::local().await else {
        return;
    };
    // With gas estimation on, the relayer would refuse the call up front.
    let relayer = s
        .relayer_with(RelayerOptions {
            policies: json!({ "gas_limit_estimation": false }),
            ..Default::default()
        })
        .await;
    let contract = fresh_address();
    s.anvil.set_code(&contract, ALWAYS_REVERTS).await.unwrap();

    let sent = relayer
        .send(json!({
            "to": contract, "value": 0, "data": "0x12345678", "gas_limit": 100_000, "speed": "fast"
        }))
        .await;
    let tx = relayer.wait_for(&sent.id, "failed", SETTLE).await;

    let receipt = s
        .anvil
        .receipt(tx.hash.as_deref().expect("mined transaction has a hash"))
        .await
        .unwrap()
        .expect("the transaction was mined");
    assert_eq!(receipt["status"], "0x0");
    assert!(tx.status_reason.is_some(), "failure has a reason: {tx:?}");

    // A revert uses up its nonce; the relayer must carry on with the next one.
    let recipient = fresh_address();
    let next = relayer.send(transfer(&recipient, 1)).await;
    let next = relayer.wait_for(&next.id, "confirmed", SETTLE).await;
    assert_eq!(next.nonce, Some(1));
    relayer.cleanup().await;
}

#[tokio::test]
#[serial]
async fn idempotency_key_sends_once_under_concurrent_retries() {
    let Some(s) = Scenario::local().await else {
        return;
    };
    let relayer = s.relayer().await;
    let recipient = fresh_address();
    let key = uuid::Uuid::new_v4().to_string();
    let request = transfer(&recipient, 5);

    let attempts = join_all((0..8).map(|_| {
        s.client
            .send_transaction_idempotent(&relayer.id, &key, &request)
    }))
    .await;
    let mut ids = BTreeSet::new();
    for attempt in attempts {
        match attempt {
            Ok(tx) => {
                ids.insert(tx.id);
            }
            // A retry that overlaps the first request may be told to wait.
            Err(error) => {
                expect_status(Err::<(), _>(error), StatusCode::CONFLICT);
            }
        }
    }
    assert_eq!(ids.len(), 1, "one key must create one transaction: {ids:?}");

    let id = ids.first().unwrap();
    relayer.wait_for(id, "confirmed", SETTLE).await;

    // Replays keep working after confirmation, and still send nothing.
    let replay = s
        .client
        .send_transaction_idempotent(&relayer.id, &key, &request)
        .await
        .expect("replay");
    assert_eq!(&replay.id, id);
    expect_status(
        s.client
            .send_transaction_idempotent(&relayer.id, &key, &transfer(&recipient, 6))
            .await,
        StatusCode::UNPROCESSABLE_ENTITY,
    );
    s.assert_received(&recipient, 5).await;
    assert_eq!(s.anvil.mined_nonce(&relayer.address).await.unwrap(), 1);
    relayer.cleanup().await;
}

#[tokio::test]
#[serial]
async fn balance_endpoint_follows_the_chain() {
    let Some(s) = Scenario::local().await else {
        return;
    };
    let relayer = s.relayer().await;
    let sent = relayer.send(transfer(&fresh_address(), 1_000)).await;
    relayer.wait_for(&sent.id, "confirmed", SETTLE).await;

    let on_chain = s.anvil.balance(&relayer.address).await.unwrap().to_string();
    eventually("the API balance to match the chain", SETTLE, || async {
        let reported = s.client.get_relayer_balance(&relayer.id).await.unwrap();
        // u128 values are serialized as strings or numbers depending on size.
        let reported = reported["balance"].to_string();
        (reported.trim_matches('"') == on_chain).then_some(())
    })
    .await;
    relayer.cleanup().await;
}
