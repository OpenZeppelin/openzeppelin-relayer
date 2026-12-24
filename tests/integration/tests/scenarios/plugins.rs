//! Plugins can drive the relayer, and are held to the same rules as API callers.

use crate::integration::common::scenario::{fresh_address, RelayerOptions, Scenario};
use serde_json::{json, Value};
use serial_test::serial;

const PLUGIN: &str = "e2e-send";

#[tokio::test]
#[serial]
async fn plugin_sends_a_transaction_and_waits_for_it() {
    let Some(s) = Scenario::local().await else {
        return;
    };
    let relayer = s.relayer().await;
    let recipient = fresh_address();

    let (status, body) = s
        .client
        .call_plugin_post_raw(
            PLUGIN,
            "",
            json!({ "relayer_id": relayer.id, "to": recipient, "value": 21 }),
        )
        .await
        .expect("call plugin");
    assert_eq!(status, 200, "{body}");
    let data = &serde_json::from_str::<Value>(&body).unwrap()["data"];
    assert!(
        ["mined", "confirmed"].contains(&data["status"].as_str().unwrap_or_default()),
        "{body}"
    );

    s.assert_received(&recipient, 21).await;
    let tx = relayer.get(data["id"].as_str().expect("id")).await;
    assert_eq!(tx.nonce, Some(0));
    relayer.cleanup().await;
}

#[tokio::test]
#[serial]
async fn plugin_cannot_bypass_the_receiver_whitelist() {
    let Some(s) = Scenario::local().await else {
        return;
    };
    let relayer = s
        .relayer_with(RelayerOptions {
            policies: json!({ "whitelist_receivers": [fresh_address()] }),
            ..Default::default()
        })
        .await;
    let forbidden = fresh_address();

    let (status, body) = s
        .client
        .call_plugin_post_raw(
            PLUGIN,
            "",
            json!({ "relayer_id": relayer.id, "to": forbidden, "value": 21 }),
        )
        .await
        .expect("call plugin");
    assert_ne!(status, 200, "{body}");
    assert!(body.contains("not whitelisted"), "{body}");
    s.assert_received(&forbidden, 0).await;
    assert!(s
        .client
        .list_relayer_transactions(&relayer.id, 1, 10)
        .await
        .unwrap()
        .is_empty());
    relayer.cleanup().await;
}
