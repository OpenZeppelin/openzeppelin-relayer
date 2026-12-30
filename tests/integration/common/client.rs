//! HTTP client for OpenZeppelin Relayer API
//!
//! Every endpoint goes through [`RelayerClient::execute`], so authentication,
//! error handling and envelope parsing live in one place. A non-2xx answer is
//! returned as an [`ApiFailure`], which keeps the HTTP status so tests can assert
//! on it (see [`expect_status`]) instead of matching substrings of a message.

use eyre::{Context, Result};
use openzeppelin_relayer::models::{
    relayer::{CreateRelayerRequest, RelayerResponse},
    signer::SignerResponse,
    ApiResponse, NetworkResponse, NotificationCreateRequest, NotificationResponse,
    NotificationUpdateRequest, PaginationMeta, PluginModel, UpdateNetworkRequest,
};
use reqwest::{Client as HttpClient, Method, StatusCode};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use std::env;
use std::time::Duration;

use super::strict_e2e_enabled;

/// Upper bound for one API call, so a hung relayer fails a test instead of the CI job.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// A non-success HTTP answer from the relayer API.
#[derive(Debug, thiserror::Error)]
#[error("API request failed with status {status}: {body}")]
pub struct ApiFailure {
    pub status: StatusCode,
    pub body: String,
}

/// Asserts that `result` is an API failure with exactly `expected` status and
/// returns the response body for further assertions.
#[track_caller]
pub fn expect_status<T: std::fmt::Debug>(result: Result<T>, expected: StatusCode) -> String {
    let error = match result {
        Ok(value) => panic!("expected HTTP {expected}, but the call succeeded: {value:?}"),
        Err(error) => error,
    };
    let Some(failure) = error.downcast_ref::<ApiFailure>() else {
        panic!("expected HTTP {expected}, but the call failed without an API answer: {error:?}");
    };
    assert_eq!(
        failure.status, expected,
        "unexpected status, body: {}",
        failure.body
    );
    failure.body.clone()
}

/// Client for requests that [`RelayerClient`] cannot make, such as a wrong key or a
/// malformed body. Ignores proxy settings, because the relayer usually runs locally.
pub fn raw_http_client() -> HttpClient {
    HttpClient::builder()
        .no_proxy()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .expect("HTTP client")
}

/// HTTP client for OpenZeppelin Relayer API
#[derive(Debug, Clone)]
pub struct RelayerClient {
    base_url: String,
    api_key: String,
    client: HttpClient,
}

impl RelayerClient {
    /// Creates a new RelayerClient from environment variables
    ///
    /// # Environment Variables
    ///
    /// - `RELAYER_BASE_URL`: Base URL for the relayer API (default `http://localhost:8080`)
    /// - `API_KEY`: API key for authentication (required)
    pub fn from_env() -> Result<Self> {
        let base_url =
            env::var("RELAYER_BASE_URL").unwrap_or_else(|_| "http://localhost:8080".to_string());
        let api_key = env::var("API_KEY").wrap_err("API_KEY environment variable not set")?;
        let client = HttpClient::builder()
            .no_proxy()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .wrap_err("Failed to build HTTP client")?;

        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
            client,
        })
    }

    /// Builds a client and checks whether the relayer API is reachable.
    ///
    /// When the relayer is not available this panics in strict mode (the
    /// default) and returns `None` with `STRICT_E2E=false`.
    pub async fn from_env_or_skip() -> Option<Self> {
        let checked = async {
            let client = Self::from_env()?;
            client.health().await?;
            Ok::<_, eyre::Report>(client)
        }
        .await;

        match checked {
            Ok(client) => Some(client),
            Err(error) if strict_e2e_enabled() => {
                panic!("relayer is not available (set STRICT_E2E=false to skip): {error:#}")
            }
            Err(error) => {
                eprintln!("SKIPPED: relayer is not available: {error:#}");
                None
            }
        }
    }

    // ------------------------------------------------------------------------
    // Transport
    // ------------------------------------------------------------------------

    /// Sends an authenticated request and returns status and body, whatever the status is.
    pub async fn raw(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(StatusCode, String)> {
        self.raw_with_headers(method, path, body, &[]).await
    }

    async fn raw_with_headers(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        headers: &[(&str, &str)],
    ) -> Result<(StatusCode, String)> {
        let url = format!("{}/api/v1{}", self.base_url, path);
        let mut request = self.client.request(method, &url).bearer_auth(&self.api_key);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request
            .send()
            .await
            .wrap_err_with(|| format!("Failed to send request to {url}"))?;
        let status = response.status();
        let body = response
            .text()
            .await
            .wrap_err("Failed to read response body")?;
        Ok((status, body))
    }

    /// Sends a request and turns every non-2xx answer into an [`ApiFailure`].
    async fn execute(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        headers: &[(&str, &str)],
    ) -> Result<String> {
        let (status, body) = self.raw_with_headers(method, path, body, headers).await?;
        if !status.is_success() {
            return Err(ApiFailure { status, body }.into());
        }
        Ok(body)
    }

    async fn envelope<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        headers: &[(&str, &str)],
    ) -> Result<PaginatedData<T>> {
        let body = self.execute(method, path, body, headers).await?;
        let response: ApiResponse<T> = serde_json::from_str(&body)
            .wrap_err_with(|| format!("Failed to parse response: {body}"))?;
        Ok(PaginatedData {
            items: response
                .data
                .ok_or_else(|| eyre::eyre!("API response missing data field: {body}"))?,
            pagination: response.pagination,
        })
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        Ok(self.envelope(Method::GET, path, None, &[]).await?.items)
    }

    async fn send<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: impl Serialize,
    ) -> Result<T> {
        let body = serde_json::to_value(body)?;
        Ok(self.envelope(method, path, Some(&body), &[]).await?.items)
    }

    async fn delete(&self, path: &str) -> Result<()> {
        self.execute(Method::DELETE, path, None, &[]).await?;
        Ok(())
    }

    fn page_query(page: Option<usize>, per_page: Option<usize>) -> String {
        let params: Vec<String> = [("page", page), ("per_page", per_page)]
            .into_iter()
            .filter_map(|(name, value)| value.map(|v| format!("{name}={v}")))
            .collect();
        if params.is_empty() {
            String::new()
        } else {
            format!("?{}", params.join("&"))
        }
    }

    // ------------------------------------------------------------------------
    // Health
    // ------------------------------------------------------------------------

    /// GET /api/v1/health
    pub async fn health(&self) -> Result<HealthResponse> {
        // Health endpoint returns plain text "OK"
        let body = self.execute(Method::GET, "/health", None, &[]).await?;
        Ok(HealthResponse {
            status: body.trim().to_lowercase(),
        })
    }

    /// GET /api/v1/ready. Answers 200 when ready and 503 when not; both are parsed.
    pub async fn readiness(&self) -> Result<ReadinessCheckResponse> {
        let (status, body) = self.raw(Method::GET, "/ready", None).await?;
        if status != StatusCode::OK && status != StatusCode::SERVICE_UNAVAILABLE {
            return Err(ApiFailure { status, body }.into());
        }
        let readiness: ReadinessResponse = serde_json::from_str(&body)
            .wrap_err_with(|| format!("Failed to parse readiness response: {body}"))?;
        Ok(ReadinessCheckResponse {
            http_status: status.as_u16(),
            readiness,
        })
    }

    // ------------------------------------------------------------------------
    // Relayers
    // ------------------------------------------------------------------------

    pub async fn create_relayer(&self, request: CreateRelayerRequest) -> Result<RelayerResponse> {
        self.send(Method::POST, "/relayers", request).await
    }

    /// Updates a relayer using JSON Merge Patch (RFC 7396)
    pub async fn update_relayer(&self, relayer_id: &str, patch: Value) -> Result<RelayerResponse> {
        self.send(Method::PATCH, &format!("/relayers/{relayer_id}"), patch)
            .await
    }

    pub async fn get_relayer(&self, relayer_id: &str) -> Result<RelayerResponse> {
        self.get(&format!("/relayers/{relayer_id}")).await
    }

    pub async fn delete_relayer(&self, relayer_id: &str) -> Result<()> {
        self.delete(&format!("/relayers/{relayer_id}")).await
    }

    pub async fn list_relayers(&self) -> Result<Vec<RelayerResponse>> {
        self.get("/relayers?per_page=100").await
    }

    pub async fn get_relayer_status(&self, relayer_id: &str) -> Result<Value> {
        self.get(&format!("/relayers/{relayer_id}/status")).await
    }

    pub async fn get_relayer_balance(&self, relayer_id: &str) -> Result<Value> {
        self.get(&format!("/relayers/{relayer_id}/balance")).await
    }

    /// Forwards a JSON-RPC request. The answer is a plain JSON-RPC response,
    /// not wrapped in the usual API envelope.
    pub async fn relayer_rpc(&self, relayer_id: &str, request: Value) -> Result<Value> {
        let path = format!("/relayers/{relayer_id}/rpc");
        let body = self
            .execute(Method::POST, &path, Some(&request), &[])
            .await?;
        serde_json::from_str(&body).wrap_err_with(|| format!("Failed to parse response: {body}"))
    }

    pub async fn sign_data(&self, relayer_id: &str, request: Value) -> Result<Value> {
        self.send(
            Method::POST,
            &format!("/relayers/{relayer_id}/sign"),
            request,
        )
        .await
    }

    pub async fn sign_typed_data(&self, relayer_id: &str, request: Value) -> Result<Value> {
        self.send(
            Method::POST,
            &format!("/relayers/{relayer_id}/sign-typed-data"),
            request,
        )
        .await
    }

    pub async fn sign_transaction_payload(
        &self,
        relayer_id: &str,
        request: Value,
    ) -> Result<Value> {
        self.send(
            Method::POST,
            &format!("/relayers/{relayer_id}/sign-transaction"),
            request,
        )
        .await
    }

    // ------------------------------------------------------------------------
    // Transactions
    // ------------------------------------------------------------------------

    pub async fn send_transaction(
        &self,
        relayer_id: &str,
        request: Value,
    ) -> Result<TransactionResponse> {
        self.send(
            Method::POST,
            &format!("/relayers/{relayer_id}/transactions"),
            request,
        )
        .await
    }

    /// Sends a transaction with an `Idempotency-Key` header.
    pub async fn send_transaction_idempotent(
        &self,
        relayer_id: &str,
        idempotency_key: &str,
        request: &Value,
    ) -> Result<TransactionResponse> {
        Ok(self
            .envelope(
                Method::POST,
                &format!("/relayers/{relayer_id}/transactions"),
                Some(request),
                &[("Idempotency-Key", idempotency_key)],
            )
            .await?
            .items)
    }

    pub async fn get_transaction(
        &self,
        relayer_id: &str,
        tx_id: &str,
    ) -> Result<TransactionResponse> {
        self.get(&format!("/relayers/{relayer_id}/transactions/{tx_id}"))
            .await
    }

    pub async fn list_relayer_transactions(
        &self,
        relayer_id: &str,
        page: usize,
        per_page: usize,
    ) -> Result<Vec<TransactionResponse>> {
        self.get(&format!(
            "/relayers/{relayer_id}/transactions?page={page}&per_page={per_page}"
        ))
        .await
    }

    pub async fn get_transaction_by_nonce(
        &self,
        relayer_id: &str,
        nonce: u64,
    ) -> Result<TransactionResponse> {
        self.get(&format!(
            "/relayers/{relayer_id}/transactions/by-nonce/{nonce}"
        ))
        .await
    }

    pub async fn delete_pending_transactions(&self, relayer_id: &str) -> Result<Value> {
        let body = self
            .execute(
                Method::DELETE,
                &format!("/relayers/{relayer_id}/transactions/pending"),
                None,
                &[],
            )
            .await?;
        serde_json::from_str(&body).wrap_err_with(|| format!("Failed to parse response: {body}"))
    }

    pub async fn cancel_transaction(
        &self,
        relayer_id: &str,
        tx_id: &str,
    ) -> Result<TransactionResponse> {
        Ok(self
            .envelope(
                Method::DELETE,
                &format!("/relayers/{relayer_id}/transactions/{tx_id}"),
                None,
                &[],
            )
            .await?
            .items)
    }

    pub async fn replace_transaction(
        &self,
        relayer_id: &str,
        tx_id: &str,
        request: Value,
    ) -> Result<TransactionResponse> {
        self.send(
            Method::PUT,
            &format!("/relayers/{relayer_id}/transactions/{tx_id}"),
            request,
        )
        .await
    }

    pub async fn quote_sponsored_transaction(
        &self,
        relayer_id: &str,
        request: Value,
    ) -> Result<Value> {
        self.send(
            Method::POST,
            &format!("/relayers/{relayer_id}/transactions/sponsored/quote"),
            request,
        )
        .await
    }

    pub async fn build_sponsored_transaction(
        &self,
        relayer_id: &str,
        request: Value,
    ) -> Result<Value> {
        self.send(
            Method::POST,
            &format!("/relayers/{relayer_id}/transactions/sponsored/build"),
            request,
        )
        .await
    }

    // ------------------------------------------------------------------------
    // Signers
    // ------------------------------------------------------------------------

    pub async fn list_signers(
        &self,
        page: Option<usize>,
        per_page: Option<usize>,
    ) -> Result<Vec<SignerResponse>> {
        self.get(&format!("/signers{}", Self::page_query(page, per_page)))
            .await
    }

    pub async fn list_signers_paginated(
        &self,
        page: usize,
        per_page: usize,
    ) -> Result<PaginatedData<Vec<SignerResponse>>> {
        let query = Self::page_query(Some(page), Some(per_page));
        self.envelope(Method::GET, &format!("/signers{query}"), None, &[])
            .await
    }

    pub async fn get_signer(&self, signer_id: &str) -> Result<SignerResponse> {
        self.get(&format!("/signers/{signer_id}")).await
    }

    pub async fn create_signer(&self, request: Value) -> Result<SignerResponse> {
        self.send(Method::POST, "/signers", request).await
    }

    pub async fn update_signer(&self, signer_id: &str, request: Value) -> Result<SignerResponse> {
        self.send(Method::PATCH, &format!("/signers/{signer_id}"), request)
            .await
    }

    pub async fn delete_signer(&self, signer_id: &str) -> Result<()> {
        self.delete(&format!("/signers/{signer_id}")).await
    }

    // ------------------------------------------------------------------------
    // Networks
    // ------------------------------------------------------------------------

    pub async fn list_networks(
        &self,
        page: Option<usize>,
        per_page: Option<usize>,
    ) -> Result<Vec<NetworkResponse>> {
        self.get(&format!("/networks{}", Self::page_query(page, per_page)))
            .await
    }

    pub async fn list_networks_paginated(
        &self,
        page: usize,
        per_page: usize,
    ) -> Result<PaginatedData<Vec<NetworkResponse>>> {
        let query = Self::page_query(Some(page), Some(per_page));
        self.envelope(Method::GET, &format!("/networks{query}"), None, &[])
            .await
    }

    pub async fn get_network(&self, network_id: &str) -> Result<NetworkResponse> {
        self.get(&format!("/networks/{network_id}")).await
    }

    pub async fn update_network(
        &self,
        network_id: &str,
        request: UpdateNetworkRequest,
    ) -> Result<NetworkResponse> {
        self.send(Method::PATCH, &format!("/networks/{network_id}"), request)
            .await
    }

    // ------------------------------------------------------------------------
    // Notifications
    // ------------------------------------------------------------------------

    pub async fn list_notifications(
        &self,
        page: Option<usize>,
        per_page: Option<usize>,
    ) -> Result<Vec<NotificationResponse>> {
        self.get(&format!(
            "/notifications{}",
            Self::page_query(page, per_page)
        ))
        .await
    }

    pub async fn get_notification(&self, notification_id: &str) -> Result<NotificationResponse> {
        self.get(&format!("/notifications/{notification_id}")).await
    }

    pub async fn create_notification(
        &self,
        request: NotificationCreateRequest,
    ) -> Result<NotificationResponse> {
        self.send(Method::POST, "/notifications", request).await
    }

    pub async fn update_notification(
        &self,
        notification_id: &str,
        request: NotificationUpdateRequest,
    ) -> Result<NotificationResponse> {
        self.send(
            Method::PATCH,
            &format!("/notifications/{notification_id}"),
            request,
        )
        .await
    }

    pub async fn delete_notification(&self, notification_id: &str) -> Result<()> {
        self.delete(&format!("/notifications/{notification_id}"))
            .await
    }

    // ------------------------------------------------------------------------
    // Plugins
    // ------------------------------------------------------------------------

    pub async fn list_plugins(
        &self,
        page: Option<usize>,
        per_page: Option<usize>,
    ) -> Result<Vec<PluginModel>> {
        self.get(&format!("/plugins{}", Self::page_query(page, per_page)))
            .await
    }

    pub async fn get_plugin(&self, plugin_id: &str) -> Result<PluginModel> {
        self.get(&format!("/plugins/{plugin_id}")).await
    }

    pub async fn update_plugin(&self, plugin_id: &str, request: Value) -> Result<PluginModel> {
        self.send(Method::PATCH, &format!("/plugins/{plugin_id}"), request)
            .await
    }

    pub async fn call_plugin_post_raw(
        &self,
        plugin_id: &str,
        route: &str,
        request: Value,
    ) -> Result<(u16, String)> {
        let path = format!("/plugins/{plugin_id}/call{route}");
        let (status, body) = self.raw(Method::POST, &path, Some(&request)).await?;
        Ok((status.as_u16(), body))
    }

    pub async fn call_plugin_get_raw(&self, plugin_id: &str, route: &str) -> Result<(u16, String)> {
        let path = format!("/plugins/{plugin_id}/call{route}");
        let (status, body) = self.raw(Method::GET, &path, None).await?;
        Ok((status.as_u16(), body))
    }

    // ------------------------------------------------------------------------
    // API keys
    // ------------------------------------------------------------------------

    pub async fn create_api_key(&self, request: Value) -> Result<Value> {
        self.send(Method::POST, "/api-keys", request).await
    }

    pub async fn list_api_keys_paginated(
        &self,
        page: usize,
        per_page: usize,
    ) -> Result<PaginatedData<Vec<Value>>> {
        let query = Self::page_query(Some(page), Some(per_page));
        self.envelope(Method::GET, &format!("/api-keys{query}"), None, &[])
            .await
    }

    pub async fn get_api_key_permissions(&self, api_key_id: &str) -> Result<Vec<String>> {
        self.get(&format!("/api-keys/{api_key_id}/permissions"))
            .await
    }

    pub async fn delete_api_key_raw(&self, api_key_id: &str) -> Result<(u16, String)> {
        let path = format!("/api-keys/{api_key_id}");
        let (status, body) = self.raw(Method::DELETE, &path, None).await?;
        Ok((status.as_u16(), body))
    }
}

// ============================================================================
// Request/Response Models
// ============================================================================

/// Health check response (not available in src, specific to health endpoint)
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct HealthResponse {
    pub status: String,
}

/// `data` of an API envelope together with its pagination block.
#[derive(Debug, Clone)]
pub struct PaginatedData<T> {
    pub items: T,
    pub pagination: Option<PaginationMeta>,
}

/// Response body from `/api/v1/ready` endpoint.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ReadinessResponse {
    pub ready: bool,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub components: Value,
    pub timestamp: String,
}

/// Full readiness check response including HTTP status and parsed JSON body.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ReadinessCheckResponse {
    pub http_status: u16,
    pub readiness: ReadinessResponse,
}

/// Transaction fields shared by all networks, plus the EVM ones the tests assert on.
///
/// Kept separate from the server's own type on purpose: it pins the wire format,
/// so a renamed or re-typed field breaks a test instead of changing on both sides.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct TransactionResponse {
    pub id: String,
    pub relayer_id: String,
    pub status: String,
    pub status_reason: Option<String>,
    pub hash: Option<String>,
    pub nonce: Option<u64>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub is_canceled: Option<bool>,
    pub created_at: Option<String>,
    pub sent_at: Option<String>,
    pub confirmed_at: Option<String>,
}
