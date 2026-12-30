//! RPC failures do not lose or repeat transactions.

use crate::integration::common::{
    scenario::{fresh_address, transfer, RelayerOptions, Scenario, RECOVER, SETTLE},
    servers::{Fault, FaultProxy},
};
use serial_test::serial;

#[tokio::test]
#[serial]
async fn traffic_moves_to_a_healthy_rpc_when_one_fails() {
    let Some(s) = Scenario::local().await else {
        return;
    };
    let (primary, backup) = (
        FaultProxy::start(s.anvil.url()),
        FaultProxy::start(s.anvil.url()),
    );
    let relayer = s
        .relayer_with(RelayerOptions {
            rpc_urls: Some(vec![primary.url(), backup.url()]),
            ..Default::default()
        })
        .await;
    let recipient = fresh_address();

    // Each node fails in turn, so the result does not depend on which one the
    // relayer happens to prefer.
    for (down, up) in [(&primary, &backup), (&backup, &primary)] {
        up.set_fault(Fault::None);
        down.set_fault(Fault::Unavailable);
        let broadcasts_before = up.requests("eth_sendRawTransaction");
        let sent = relayer.send(transfer(&recipient, 1)).await;
        relayer.wait_for(&sent.id, "confirmed", RECOVER).await;
        assert!(up.requests("eth_sendRawTransaction") > broadcasts_before);
    }
    s.assert_received(&recipient, 2).await;
    relayer.cleanup().await;
}

#[tokio::test]
#[serial]
async fn transaction_accepted_during_an_outage_lands_after_it() {
    let Some(s) = Scenario::local().await else {
        return;
    };
    let node = FaultProxy::start(s.anvil.url());
    let relayer = s
        .relayer_with(RelayerOptions {
            rpc_urls: Some(vec![node.url()]),
            ..Default::default()
        })
        .await;
    let recipient = fresh_address();

    node.set_fault(Fault::Unavailable);
    let sent = relayer.send(transfer(&recipient, 11)).await;
    // Long enough for the first attempt and its immediate retries to fail.
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    s.assert_received(&recipient, 0).await;
    node.set_fault(Fault::None);

    relayer.wait_for(&sent.id, "confirmed", RECOVER).await;
    s.assert_received(&recipient, 11).await;
    assert_eq!(s.anvil.mined_nonce(&relayer.address).await.unwrap(), 1);
    relayer.cleanup().await;
}

#[tokio::test]
#[serial]
async fn transaction_that_expired_during_an_outage_is_never_sent() {
    let Some(s) = Scenario::local().await else {
        return;
    };
    let node = FaultProxy::start(s.anvil.url());
    let relayer = s
        .relayer_with(RelayerOptions {
            rpc_urls: Some(vec![node.url()]),
            ..Default::default()
        })
        .await;
    let recipient = fresh_address();

    node.set_fault(Fault::Unavailable);
    let mut request = transfer(&recipient, 17);
    let valid_until = chrono::Utc::now() + chrono::Duration::seconds(8);
    request["valid_until"] = valid_until.to_rfc3339().into();
    let sent = relayer.send(request).await;
    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    node.set_fault(Fault::None);

    // An empty transaction to the relayer itself uses up the nonce, so `confirmed`
    // here means "settled". `to` and the balance show that nobody was paid.
    let tx = relayer.wait_for(&sent.id, "confirmed", RECOVER).await;
    assert_eq!(
        tx.to.unwrap().to_lowercase(),
        relayer.address.to_lowercase()
    );
    s.assert_received(&recipient, 0).await;
    relayer.cleanup().await;
}

#[tokio::test]
#[serial]
async fn lost_broadcast_reply_does_not_send_twice() {
    let Some(s) = Scenario::local().await else {
        return;
    };
    let node = FaultProxy::start(s.anvil.url());
    let relayer = s
        .relayer_with(RelayerOptions {
            rpc_urls: Some(vec![node.url()]),
            ..Default::default()
        })
        .await;
    let recipient = fresh_address();

    // The node takes the transaction, the relayer is told it failed.
    node.set_fault(Fault::LoseBroadcastReply);
    let sent = relayer.send(transfer(&recipient, 13)).await;
    relayer.wait_for(&sent.id, "confirmed", RECOVER).await;
    assert!(node.requests("eth_sendRawTransaction") > 0);
    node.set_fault(Fault::None);

    s.assert_received(&recipient, 13).await;
    assert_eq!(s.anvil.mined_nonce(&relayer.address).await.unwrap(), 1);

    let next = relayer.send(transfer(&recipient, 1)).await;
    let next = relayer.wait_for(&next.id, "confirmed", SETTLE).await;
    assert_eq!(next.nonce, Some(1));
    s.assert_received(&recipient, 14).await;
    relayer.cleanup().await;
}
