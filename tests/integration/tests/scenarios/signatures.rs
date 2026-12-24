//! Signatures returned by the API verify against the relayer's address.

use crate::integration::common::scenario::Scenario;
use alloy::primitives::{eip191_hash_message, keccak256, Address, Signature, B256};
use serde_json::{json, Value};
use serial_test::serial;
use std::str::FromStr;

fn recovered(response: &Value, digest: B256) -> Address {
    let signature = response["sig"].as_str().expect("response has a signature");
    Signature::from_str(signature)
        .expect("65-byte signature")
        .recover_address_from_prehash(&digest)
        .expect("signature recovers")
}

#[tokio::test]
#[serial]
async fn message_and_typed_data_signatures_recover_to_the_relayer() {
    let Some(s) = Scenario::local().await else {
        return;
    };
    let relayer = s.relayer().await;
    let address = Address::from_str(&relayer.address).unwrap();

    let message = "Hello World";
    let response = s
        .client
        .sign_data(&relayer.id, json!({ "message": message }))
        .await
        .expect("sign message");
    assert_eq!(recovered(&response, eip191_hash_message(message)), address);

    let (domain, structure) = (B256::repeat_byte(1), B256::repeat_byte(2));
    let response = s
        .client
        .sign_typed_data(
            &relayer.id,
            json!({ "domain_separator": domain, "hash_struct_message": structure }),
        )
        .await
        .expect("sign typed data");
    let digest = keccak256([&[0x19, 0x01], domain.as_slice(), structure.as_slice()].concat());
    assert_eq!(recovered(&response, digest), address);
    relayer.cleanup().await;
}
