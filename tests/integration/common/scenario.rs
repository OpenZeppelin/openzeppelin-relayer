//! Isolated fixtures for behaviour scenarios on the local stack.
//!
//! Each scenario gets its own funded signer and relayer. Nonces, balances and
//! policies are therefore private to the test, so a stuck or failing scenario
//! cannot affect the next one, and assertions can be exact ("nonce is 20",
//! "recipient received 210 wei") instead of relative.

use super::{
    anvil::Anvil,
    client::{RelayerClient, TransactionResponse},
    registry::TestRegistry,
    strict_e2e_enabled,
};
use alloy::{primitives::U256, signers::local::PrivateKeySigner};
use eyre::Result;
use openzeppelin_relayer::models::relayer::CreateRelayerRequest;
use serde_json::{json, Value};
use std::{
    env,
    time::{Duration, Instant},
};

const ONE_ETHER: u64 = 1_000_000_000_000_000_000;
const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Time for a healthy transaction to reach a final status. The first status
/// check runs after a few seconds, so this is mostly head-room for slow CI.
pub const SETTLE: Duration = Duration::from_secs(60);

/// Time for the relayer to notice and repair a lost or stuck submission. Its
/// recovery paths wait 20-25 s before they act, then need further status checks.
pub const RECOVER: Duration = Duration::from_secs(150);

/// Handles every scenario needs: relayer API, Anvil, and the network to use.
pub struct Scenario {
    pub client: RelayerClient,
    pub anvil: Anvil,
    pub network: String,
}

impl Scenario {
    /// Connects to the local stack.
    ///
    /// Returns `None` in testnet mode, where tests cannot control the chain, or
    /// when the stack is down and strict mode is off.
    pub async fn local() -> Option<Self> {
        if env::var("MODE").is_ok_and(|mode| mode.eq_ignore_ascii_case("testnet")) {
            eprintln!("NOT APPLICABLE: scenario needs a local Anvil node");
            return None;
        }
        let client = RelayerClient::from_env_or_skip().await?;
        match Self::connect(client).await {
            Ok(scenario) => Some(scenario),
            Err(error) if strict_e2e_enabled() => panic!("local stack is not usable: {error:#}"),
            Err(error) => {
                eprintln!("SKIPPED: local stack is not usable: {error:#}");
                None
            }
        }
    }

    async fn connect(client: RelayerClient) -> Result<Self> {
        let anvil = Anvil::from_env()?;
        anvil.rpc("eth_chainId", json!([])).await?;
        let registry = TestRegistry::load()?;
        let network = registry
            .enabled_networks()
            .into_iter()
            .find(|name| {
                registry
                    .get_network(name)
                    .is_ok_and(|n| n.network_type == "evm")
            })
            .ok_or_else(|| eyre::eyre!("no enabled EVM network in the test registry"))?;
        Ok(Self {
            client,
            anvil,
            network,
        })
    }

    /// Creates a relayer with a fresh, funded key and default settings.
    pub async fn relayer(&self) -> TestRelayer {
        self.relayer_with(RelayerOptions::default()).await
    }

    pub async fn relayer_with(&self, options: RelayerOptions) -> TestRelayer {
        let key = PrivateKeySigner::random();
        let address = key.address().to_string();
        self.anvil
            .set_balance(&address, U256::from(ONE_ETHER))
            .await
            .expect("fund relayer");

        let suffix = &uuid::Uuid::new_v4().simple().to_string()[..12];
        let signer_id = format!("s-{suffix}");
        self.client
            .create_signer(json!({
                "id": signer_id,
                "type": "plain",
                "config": { "key": alloy::hex::encode(key.to_bytes()) }
            }))
            .await
            .expect("create signer");

        let mut policies = json!({ "min_balance": 0 });
        if let Some(extra) = options.policies.as_object() {
            policies
                .as_object_mut()
                .expect("policies are an object")
                .extend(extra.clone());
        }
        let request: CreateRelayerRequest = serde_json::from_value(json!({
            "id": format!("r-{suffix}"),
            "name": "Scenario relayer",
            "network": self.network,
            "paused": false,
            "network_type": "evm",
            "policies": policies,
            "signer_id": signer_id,
            "notification_id": options.notification_id,
            "custom_rpc_urls": options.rpc_urls.map(|urls| {
                urls.iter().map(|url| json!({ "url": url })).collect::<Vec<_>>()
            }),
        }))
        .expect("valid relayer request");
        let relayer = self
            .client
            .create_relayer(request)
            .await
            .expect("create relayer");

        TestRelayer {
            id: relayer.id,
            address,
            signer_id,
            client: self.client.clone(),
        }
    }

    /// Asserts that the chain delivered `expected` wei to `recipient`.
    pub async fn assert_received(&self, recipient: &str, expected: u64) {
        let balance = self.anvil.balance(recipient).await.expect("read balance");
        assert_eq!(
            balance,
            U256::from(expected),
            "recipient {recipient} holds the wrong amount on chain"
        );
    }
}

/// Settings that differ from a plain relayer.
#[derive(Default)]
pub struct RelayerOptions {
    /// Extra EVM policy fields, merged over `min_balance: 0`.
    pub policies: Value,
    pub notification_id: Option<String>,
    /// RPC URLs as the relayer sees them, replacing the network's own.
    pub rpc_urls: Option<Vec<String>>,
}

/// A relayer owned by one scenario.
pub struct TestRelayer {
    pub id: String,
    pub address: String,
    signer_id: String,
    client: RelayerClient,
}

impl TestRelayer {
    pub async fn send(&self, request: Value) -> TransactionResponse {
        self.client
            .send_transaction(&self.id, request)
            .await
            .expect("send transaction")
    }

    pub async fn get(&self, tx_id: &str) -> TransactionResponse {
        self.client
            .get_transaction(&self.id, tx_id)
            .await
            .expect("get transaction")
    }

    /// Polls until the transaction has `status`. Fails at once when it settles
    /// in a different final status, and on `timeout` reports the last state seen.
    pub async fn wait_for(
        &self,
        tx_id: &str,
        status: &str,
        timeout: Duration,
    ) -> TransactionResponse {
        let deadline = Instant::now() + timeout;
        loop {
            let tx = self.get(tx_id).await;
            if tx.status == status {
                return tx;
            }
            let is_final = matches!(
                tx.status.as_str(),
                "confirmed" | "failed" | "canceled" | "expired"
            );
            assert!(
                !is_final && Instant::now() < deadline,
                "transaction did not reach '{status}' within {timeout:?}: {tx:?}"
            );
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// Removes the relayer and its signer. Not called when a scenario fails, so
    /// the state stays available for debugging; ids are unique per run.
    pub async fn cleanup(self) {
        let deleted = async {
            self.client.delete_relayer(&self.id).await?;
            self.client.delete_signer(&self.signer_id).await
        }
        .await;
        if let Err(error) = deleted {
            eprintln!("could not remove relayer {}: {error:#}", self.id);
        }
    }
}

/// An address nobody has used, so its balance shows exactly what the test sent.
pub fn fresh_address() -> String {
    PrivateKeySigner::random().address().to_string()
}

/// A plain transfer request.
pub fn transfer(to: &str, wei: u64) -> Value {
    json!({ "to": to, "value": wei, "data": "0x", "gas_limit": 21_000, "speed": "fast" })
}

/// Polls `check` until it returns a value or `timeout` passes.
pub async fn eventually<T, F, Fut>(what: &str, timeout: Duration, mut check: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = check().await {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}
