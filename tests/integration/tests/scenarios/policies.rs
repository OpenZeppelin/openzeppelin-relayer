//! Limits the operator sets are enforced before anything reaches the chain.

use crate::integration::common::{
    client::expect_status,
    scenario::{fresh_address, transfer, RelayerOptions, Scenario, SETTLE},
};
use reqwest::StatusCode;
use serde_json::json;
use serial_test::serial;

#[tokio::test]
#[serial]
async fn whitelist_blocks_other_receivers() {
    let Some(s) = Scenario::local().await else {
        return;
    };
    let (allowed, forbidden) = (fresh_address(), fresh_address());
    let relayer = s
        .relayer_with(RelayerOptions {
            policies: json!({ "whitelist_receivers": [allowed] }),
            ..Default::default()
        })
        .await;

    let body = expect_status(
        s.client
            .send_transaction(&relayer.id, transfer(&forbidden, 1))
            .await,
        StatusCode::BAD_REQUEST,
    );
    assert!(body.contains("not whitelisted"), "{body}");

    let sent = relayer.send(transfer(&allowed, 2)).await;
    relayer.wait_for(&sent.id, "confirmed", SETTLE).await;
    s.assert_received(&allowed, 2).await;
    s.assert_received(&forbidden, 0).await;
    relayer.cleanup().await;
}

/// A replacement is a second way to choose a receiver.
#[tokio::test]
#[serial]
async fn whitelist_also_applies_to_replacements() {
    let Some(s) = Scenario::local().await else {
        return;
    };
    let (allowed, forbidden) = (fresh_address(), fresh_address());
    let relayer = s
        .relayer_with(RelayerOptions {
            policies: json!({ "whitelist_receivers": [allowed] }),
            ..Default::default()
        })
        .await;

    let sent = s
        .anvil
        .with_mining_paused(async {
            let sent = relayer.send(transfer(&allowed, 2)).await;
            relayer.wait_for(&sent.id, "submitted", SETTLE).await;
            expect_status(
                s.client
                    .replace_transaction(&relayer.id, &sent.id, transfer(&forbidden, 2))
                    .await,
                StatusCode::BAD_REQUEST,
            );
            sent
        })
        .await
        .unwrap();

    relayer.wait_for(&sent.id, "confirmed", SETTLE).await;
    s.assert_received(&allowed, 2).await;
    s.assert_received(&forbidden, 0).await;
    relayer.cleanup().await;
}

#[tokio::test]
#[serial]
async fn paused_relayer_sends_and_signs_nothing() {
    let Some(s) = Scenario::local().await else {
        return;
    };
    let relayer = s.relayer().await;
    let recipient = fresh_address();
    s.client
        .update_relayer(&relayer.id, json!({ "paused": true }))
        .await
        .expect("pause");

    let refused = s
        .client
        .send_transaction(&relayer.id, transfer(&recipient, 1))
        .await;
    let body = expect_status(refused, StatusCode::FORBIDDEN);
    assert!(body.to_lowercase().contains("paused"), "{body}");
    expect_status(
        s.client
            .sign_data(&relayer.id, json!({ "message": "0x00" }))
            .await,
        StatusCode::FORBIDDEN,
    );

    s.client
        .update_relayer(&relayer.id, json!({ "paused": false }))
        .await
        .expect("resume");
    let sent = relayer.send(transfer(&recipient, 2)).await;
    let tx = relayer.wait_for(&sent.id, "confirmed", SETTLE).await;
    assert_eq!(tx.nonce, Some(0), "refused requests must not use nonces");
    s.assert_received(&recipient, 2).await;
    relayer.cleanup().await;
}
