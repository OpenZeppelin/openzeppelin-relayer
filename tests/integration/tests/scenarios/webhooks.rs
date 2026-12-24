//! Status changes reach the configured webhook, signed.

use crate::integration::common::{
    scenario::{eventually, fresh_address, transfer, RelayerOptions, Scenario, SETTLE},
    servers::WebhookReceiver,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use hmac::{Hmac, Mac};
use openzeppelin_relayer::models::{NotificationCreateRequest, NotificationType};
use serial_test::serial;
use sha2::Sha256;

#[tokio::test]
#[serial]
async fn confirmation_is_delivered_with_a_valid_signature() {
    let Some(s) = Scenario::local().await else {
        return;
    };
    let receiver = WebhookReceiver::start();
    let signing_key = uuid::Uuid::new_v4().to_string();
    let notification = s
        .client
        .create_notification(NotificationCreateRequest {
            id: None,
            r#type: Some(NotificationType::Webhook),
            url: receiver.url(),
            signing_key: Some(signing_key.clone()),
        })
        .await
        .expect("create notification");
    let relayer = s
        .relayer_with(RelayerOptions {
            notification_id: Some(notification.id.clone()),
            ..Default::default()
        })
        .await;

    let sent = relayer.send(transfer(&fresh_address(), 1)).await;
    relayer.wait_for(&sent.id, "confirmed", SETTLE).await;
    eventually("the confirmation webhook", SETTLE, || async {
        receiver.deliveries().into_iter().find(|delivery| {
            let event = delivery.json();
            event["event"] == "transaction_update"
                && event["payload"]["id"] == sent.id.as_str()
                && event["payload"]["status"] == "confirmed"
        })
    })
    .await;

    for delivery in receiver.deliveries() {
        // Verified the way a receiver would: HMAC over the raw body.
        let signature = delivery.signature.as_deref().expect("signature header");
        let mut mac = Hmac::<Sha256>::new_from_slice(signing_key.as_bytes()).unwrap();
        mac.update(&delivery.body);
        mac.verify_slice(&STANDARD.decode(signature).unwrap())
            .expect("signature matches the delivered body");
    }
    relayer.cleanup().await;
    let _ = s.client.delete_notification(&notification.id).await;
}
