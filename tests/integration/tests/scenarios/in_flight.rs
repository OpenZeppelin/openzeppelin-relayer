//! What happens to transactions that are broadcast but not mined yet.

use crate::integration::common::{
    client::{expect_status, TransactionResponse},
    scenario::{eventually, fresh_address, transfer, Scenario, TestRelayer, RECOVER, SETTLE},
};
use alloy::primitives::U256;
use reqwest::StatusCode;
use serde_json::json;
use serial_test::serial;
use std::process::Command;

/// Sends a transfer and waits until the node holds it in its mempool.
async fn broadcast(
    s: &Scenario,
    relayer: &TestRelayer,
    recipient: &str,
    wei: u64,
) -> TransactionResponse {
    let sent = relayer.send(transfer(recipient, wei)).await;
    let tx = relayer.wait_for(&sent.id, "submitted", SETTLE).await;
    let hash = tx.hash.clone().expect("submitted transaction has a hash");
    // The relayer records `submitted` just before it sends, so a crash in between
    // cannot lose track of the transaction.
    eventually("the node to receive the transaction", SETTLE, || async {
        s.anvil
            .knows_transaction(&hash)
            .await
            .unwrap()
            .then_some(())
    })
    .await;
    tx
}

#[tokio::test]
#[serial]
async fn cancelled_transaction_never_pays_out() {
    let Some(s) = Scenario::local().await else {
        return;
    };
    let relayer = s.relayer().await;
    let recipient = fresh_address();

    let original = s
        .anvil
        .with_mining_paused(async {
            let original = broadcast(&s, &relayer, &recipient, 1_000).await;
            let canceled = s
                .client
                .cancel_transaction(&relayer.id, &original.id)
                .await
                .expect("cancel");
            assert_eq!(canceled.is_canceled, Some(true));
            // The replacement must be in the mempool before blocks resume,
            // otherwise the original could still be mined first.
            wait_for_new_hash(&s, &relayer, &original).await;
            original
        })
        .await
        .unwrap();

    let tx = relayer.wait_for(&original.id, "canceled", SETTLE).await;
    assert_eq!(
        tx.nonce, original.nonce,
        "the cancellation reuses the nonce"
    );
    s.assert_received(&recipient, 0).await;
    assert_eq!(s.anvil.mined_nonce(&relayer.address).await.unwrap(), 1);

    // The nonce was consumed, so later transactions are not blocked.
    let next = relayer.send(transfer(&recipient, 1)).await;
    relayer.wait_for(&next.id, "confirmed", SETTLE).await;
    s.assert_received(&recipient, 1).await;
    relayer.cleanup().await;
}

#[tokio::test]
#[serial]
async fn replacement_lands_instead_of_the_original() {
    let Some(s) = Scenario::local().await else {
        return;
    };
    let relayer = s.relayer().await;
    let (old_recipient, new_recipient) = (fresh_address(), fresh_address());

    let original = s
        .anvil
        .with_mining_paused(async {
            let original = broadcast(&s, &relayer, &old_recipient, 1_000).await;
            let replaced = s
                .client
                .replace_transaction(&relayer.id, &original.id, transfer(&new_recipient, 2_000))
                .await
                .expect("replace");
            assert_eq!(replaced.id, original.id, "a replacement keeps its id");
            wait_for_new_hash(&s, &relayer, &original).await;
            original
        })
        .await
        .unwrap();

    let tx = relayer.wait_for(&original.id, "confirmed", SETTLE).await;
    assert_eq!(tx.nonce, original.nonce);
    s.assert_received(&old_recipient, 0).await;
    s.assert_received(&new_recipient, 2_000).await;
    assert_eq!(s.anvil.mined_nonce(&relayer.address).await.unwrap(), 1);
    relayer.cleanup().await;
}

#[tokio::test]
#[serial]
async fn settled_transaction_cannot_be_cancelled_or_replaced() {
    let Some(s) = Scenario::local().await else {
        return;
    };
    let relayer = s.relayer().await;
    let recipient = fresh_address();
    let sent = relayer.send(transfer(&recipient, 9)).await;
    relayer.wait_for(&sent.id, "confirmed", SETTLE).await;

    expect_status(
        s.client.cancel_transaction(&relayer.id, &sent.id).await,
        StatusCode::BAD_REQUEST,
    );
    expect_status(
        s.client
            .replace_transaction(&relayer.id, &sent.id, transfer(&recipient, 10))
            .await,
        StatusCode::BAD_REQUEST,
    );
    assert_eq!(relayer.get(&sent.id).await.status, "confirmed");
    s.assert_received(&recipient, 9).await;
    relayer.cleanup().await;
}

#[tokio::test]
#[serial]
async fn one_relayer_cannot_reach_anothers_transaction() {
    let Some(s) = Scenario::local().await else {
        return;
    };
    let (owner, other) = (s.relayer().await, s.relayer().await);
    let recipient = fresh_address();

    let tx = s
        .anvil
        .with_mining_paused(async {
            let tx = broadcast(&s, &owner, &recipient, 3).await;
            expect_status(
                s.client.cancel_transaction(&other.id, &tx.id).await,
                StatusCode::NOT_FOUND,
            );
            expect_status(
                s.client
                    .replace_transaction(&other.id, &tx.id, transfer(&recipient, 4))
                    .await,
                StatusCode::NOT_FOUND,
            );
            tx
        })
        .await
        .unwrap();

    owner.wait_for(&tx.id, "confirmed", SETTLE).await;
    s.assert_received(&recipient, 3).await;
    owner.cleanup().await;
    other.cleanup().await;
}

/// Kills the relayer with transactions in flight. Needs a persistent store and a
/// stack that can restart the process, both provided by
/// `scripts/run-e2e.sh --storage redis`.
#[tokio::test]
#[serial]
async fn transactions_in_flight_survive_a_crash() {
    const COUNT: u64 = 5;
    let Some(s) = Scenario::local().await else {
        return;
    };
    let persistent = std::env::var("REPOSITORY_STORAGE_TYPE").is_ok_and(|v| v == "redis");
    let (true, Ok(stack_script)) = (persistent, std::env::var("E2E_STACK_SCRIPT")) else {
        eprintln!("NOT APPLICABLE: needs scripts/run-e2e.sh --storage redis");
        return;
    };
    let relayer = s.relayer().await;
    let recipient = fresh_address();

    let ids = s
        .anvil
        .with_mining_paused(async {
            // One is known to be broadcast. The others were only just accepted,
            // so the crash catches them at whatever step they have reached.
            let mut ids = vec![broadcast(&s, &relayer, &recipient, 1).await.id];
            for wei in 2..=COUNT {
                ids.push(relayer.send(transfer(&recipient, wei)).await.id);
            }
            let status = Command::new(&stack_script)
                .arg("crash-relayer")
                .status()
                .expect("run the stack script");
            assert!(status.success(), "the relayer did not come back");
            ids
        })
        .await
        .unwrap();

    for id in &ids {
        relayer.wait_for(id, "confirmed", RECOVER).await;
    }
    s.assert_received(&recipient, (1..=COUNT).sum()).await;

    // New work continues from the right nonce.
    let next = relayer.send(transfer(&recipient, 100)).await;
    relayer.wait_for(&next.id, "confirmed", SETTLE).await;
    assert_eq!(
        s.anvil.balance(&recipient).await.unwrap(),
        U256::from((1..=COUNT).sum::<u64>() + 100)
    );
    relayer.cleanup().await;
}

/// Waits until a different payload than `original` was accepted by the node.
async fn wait_for_new_hash(s: &Scenario, relayer: &TestRelayer, original: &TransactionResponse) {
    eventually("the replacement to be broadcast", SETTLE, || async {
        let hash = relayer.get(&original.id).await.hash?;
        let replaced = Some(&hash) != original.hash.as_ref();
        (replaced && s.anvil.knows_transaction(&hash).await.unwrap()).then_some(())
    })
    .await;
}

#[tokio::test]
#[serial]
async fn unknown_transaction_is_not_found() {
    let Some(s) = Scenario::local().await else {
        return;
    };
    let relayer = s.relayer().await;
    let id = uuid::Uuid::new_v4().to_string();
    expect_status(
        s.client.get_transaction(&relayer.id, &id).await,
        StatusCode::NOT_FOUND,
    );
    expect_status(
        s.client.cancel_transaction(&relayer.id, &id).await,
        StatusCode::NOT_FOUND,
    );
    expect_status(
        s.client
            .replace_transaction(
                &relayer.id,
                &id,
                json!({ "to": relayer.address, "value": 0, "data": "0x", "gas_limit": 21_000, "speed": "fast" }),
            )
            .await,
        StatusCode::NOT_FOUND,
    );
    relayer.cleanup().await;
}
