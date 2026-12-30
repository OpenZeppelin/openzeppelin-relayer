//! Direct access to the Anvil node behind the relayer.
//!
//! Tests use this as an oracle that is independent of the relayer: a transfer
//! counts as delivered when the chain says so, not when the API says so. It also
//! gives tests control over mining, which is the only way to hold a transaction
//! in flight long enough to cancel, replace or restart around it.

use alloy::primitives::U256;
use eyre::{Context, Result};
use futures::FutureExt;
use serde_json::{json, Value};
use std::{
    env,
    future::Future,
    panic::{resume_unwind, AssertUnwindSafe},
    time::Duration,
};

/// Seconds between blocks while mining is on. Matches `anvil --block-time 1`.
const BLOCK_TIME_SECS: u64 = 1;

/// JSON-RPC client for the Anvil node of the local test stack.
#[derive(Debug, Clone)]
pub struct Anvil {
    url: String,
    http: reqwest::Client,
}

impl Anvil {
    /// `ANVIL_RPC_URL` is the node's address as seen from the test process
    /// (default `http://localhost:8545`).
    pub fn from_env() -> Result<Self> {
        let url = env::var("ANVIL_RPC_URL").unwrap_or_else(|_| "http://localhost:8545".to_string());
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self { url, http })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub async fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        let response: Value = self
            .http
            .post(&self.url)
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
            .send()
            .await
            .wrap_err_with(|| format!("Anvil is not reachable at {}", self.url))?
            .json()
            .await
            .wrap_err_with(|| format!("{method} did not return JSON"))?;
        if let Some(error) = response.get("error") {
            return Err(eyre::eyre!("{method} failed: {error}"));
        }
        Ok(response["result"].clone())
    }

    async fn rpc_u256(&self, method: &str, params: Value) -> Result<U256> {
        let value = self.rpc(method, params).await?;
        serde_json::from_value(value.clone())
            .wrap_err_with(|| format!("{method} returned a non-numeric result: {value}"))
    }

    pub async fn balance(&self, address: &str) -> Result<U256> {
        self.rpc_u256("eth_getBalance", json!([address, "latest"]))
            .await
    }

    pub async fn set_balance(&self, address: &str, wei: U256) -> Result<()> {
        self.rpc("anvil_setBalance", json!([address, wei])).await?;
        Ok(())
    }

    /// Number of mined transactions sent from `address`.
    pub async fn mined_nonce(&self, address: &str) -> Result<u64> {
        let nonce = self
            .rpc_u256("eth_getTransactionCount", json!([address, "latest"]))
            .await?;
        Ok(nonce.to::<u64>())
    }

    /// Installs runtime bytecode at `address`.
    pub async fn set_code(&self, address: &str, bytecode: &str) -> Result<()> {
        self.rpc("anvil_setCode", json!([address, bytecode]))
            .await?;
        Ok(())
    }

    /// Reads a contract, returning the raw hex result.
    pub async fn call(&self, to: &str, data: &str) -> Result<String> {
        let result = self
            .rpc("eth_call", json!([{"to": to, "data": data}, "latest"]))
            .await?;
        result
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| eyre::eyre!("eth_call returned {result}"))
    }

    pub async fn receipt(&self, hash: &str) -> Result<Option<Value>> {
        let receipt = self.rpc("eth_getTransactionReceipt", json!([hash])).await?;
        Ok((!receipt.is_null()).then_some(receipt))
    }

    /// Whether the node knows the transaction, mined or not.
    pub async fn knows_transaction(&self, hash: &str) -> Result<bool> {
        let tx = self.rpc("eth_getTransactionByHash", json!([hash])).await?;
        Ok(!tx.is_null())
    }

    /// Runs `body` with block production stopped, so submitted transactions stay
    /// in the mempool. Mining resumes afterwards even if `body` fails or panics;
    /// otherwise one failure would stall every later test.
    pub async fn with_mining_paused<T>(&self, body: impl Future<Output = T>) -> Result<T> {
        self.rpc("evm_setIntervalMining", json!([0])).await?;
        let outcome = AssertUnwindSafe(body).catch_unwind().await;
        let resumed = self
            .rpc("evm_setIntervalMining", json!([BLOCK_TIME_SECS]))
            .await;
        let value = outcome.unwrap_or_else(|panic| resume_unwind(panic));
        resumed?;
        Ok(value)
    }
}
