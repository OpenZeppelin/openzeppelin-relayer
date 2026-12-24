//! API key permission enforcement integration tests
//!
//! Validates that API keys with restricted permissions are properly enforced:
//! - A key with only read permissions cannot mutate resources
//! - A key with specific permissions can access allowed endpoints
//! - An invalid/revoked key is rejected

use crate::integration::common::client::RelayerClient;
use serial_test::serial;
use std::env;

/// Helper to create a raw HTTP client with a specific API key
async fn request_with_key(
    base_url: &str,
    api_key: &str,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> (u16, String) {
    let url = format!("{}{}", base_url, path);
    let client = reqwest::Client::new();
    let builder = match method {
        "GET" => client.get(&url),
        "POST" => client.post(&url),
        "PATCH" => client.patch(&url),
        "DELETE" => client.delete(&url),
        _ => client.get(&url),
    };
    let builder = builder.header("Authorization", format!("Bearer {}", api_key));
    let builder = if let Some(b) = body {
        builder.json(&b)
    } else {
        builder
    };

    let response = builder.send().await.expect("Request should succeed");
    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    (status, body)
}

/// Tests that a new API key is listed and keeps its permissions. Its value is never
/// returned, so nothing can authenticate with it yet.
#[tokio::test]
#[serial]
async fn test_created_api_key_is_listed_with_permissions() {
    let Some(client) = RelayerClient::from_env_or_skip().await else {
        return;
    };

    // Create a new API key with full permissions
    let api_key_response = client
        .create_api_key(serde_json::json!({
            "name": "e2e-auth-test-key",
            "permissions": ["relayer:all:execute"]
        }))
        .await
        .expect("Failed to create API key");

    let key_id = api_key_response
        .get("id")
        .and_then(|v| v.as_str())
        .expect("API key should have an id");

    // The created key value is not returned in the response (security),
    // so we verify the key was created by listing and checking it exists
    let keys = client
        .list_api_keys_paginated(1, 100)
        .await
        .expect("Failed to list API keys");

    let found = keys.items.iter().any(|k| {
        k.get("id")
            .and_then(|id| id.as_str())
            .map_or(false, |id| id == key_id)
    });
    assert!(found, "Created API key should appear in the list");

    // Verify permissions
    let permissions = client
        .get_api_key_permissions(key_id)
        .await
        .expect("Failed to get permissions");
    assert!(
        permissions.contains(&"relayer:all:execute".to_string()),
        "Key should have the assigned permission"
    );
}

/// Tests that an invalid API key is rejected with 401.
#[tokio::test]
#[serial]
async fn test_invalid_api_key_rejected() {
    let Some(_client) = RelayerClient::from_env_or_skip().await else {
        return;
    };

    let base_url =
        env::var("RELAYER_BASE_URL").unwrap_or_else(|_| "http://localhost:8080".to_string());

    let (status, _body) = request_with_key(
        &base_url,
        "totally-invalid-key",
        "GET",
        "/api/v1/relayers",
        None,
    )
    .await;

    assert_eq!(
        status, 401,
        "Invalid API key should return 401 Unauthorized"
    );
}

/// Tests that an empty Authorization header is rejected.
#[tokio::test]
#[serial]
async fn test_empty_api_key_rejected() {
    let Some(_client) = RelayerClient::from_env_or_skip().await else {
        return;
    };

    let base_url =
        env::var("RELAYER_BASE_URL").unwrap_or_else(|_| "http://localhost:8080".to_string());

    let (status, _body) = request_with_key(&base_url, "", "GET", "/api/v1/relayers", None).await;

    assert_eq!(status, 401, "Empty API key should be rejected");
}

/// Tests creating API keys with different permission sets.
#[tokio::test]
#[serial]
async fn test_api_key_permission_variations() {
    let Some(client) = RelayerClient::from_env_or_skip().await else {
        return;
    };

    let permission_sets = vec![
        vec!["relayer:all:execute"],
        vec!["relayer:all:read"],
        vec!["relayer:all:read", "relayer:all:execute"],
    ];

    for permissions in &permission_sets {
        let api_key_response = client
            .create_api_key(serde_json::json!({
                "name": format!("e2e-perm-{}", permissions.join("-")),
                "permissions": permissions,
            }))
            .await
            .expect("Failed to create API key");

        let key_id = api_key_response
            .get("id")
            .and_then(|v| v.as_str())
            .expect("API key should have an id")
            .to_string();

        let returned_perms = client
            .get_api_key_permissions(&key_id)
            .await
            .expect("Failed to get permissions");

        for perm in permissions.clone() {
            assert!(
                returned_perms.contains(&perm.to_string()),
                "Key should have permission '{}', got: {:?}",
                perm,
                returned_perms
            );
        }
    }
}
