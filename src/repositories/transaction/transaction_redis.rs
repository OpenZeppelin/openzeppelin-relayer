//! Redis-backed implementation of the TransactionRepository.

use crate::config::ServerConfig;
use crate::constants::{ALL_TRANSACTION_STATUSES, FINAL_TRANSACTION_STATUSES};
use crate::domain::transaction::common::is_final_state;
use crate::metrics::{
    TRANSACTIONS_BY_STATUS, TRANSACTIONS_CREATED, TRANSACTIONS_FAILED,
    TRANSACTIONS_INSUFFICIENT_FEE_FAILED, TRANSACTIONS_INSUFFICIENT_FEE_SUCCESS,
    TRANSACTIONS_SUBMITTED, TRANSACTIONS_SUCCESS, TRANSACTIONS_TRY_AGAIN_LATER_FAILED,
    TRANSACTIONS_TRY_AGAIN_LATER_SUCCESS, TRANSACTION_PROCESSING_TIME,
};
use crate::models::{
    NetworkTransactionData, PaginationQuery, RepositoryError, TransactionRepoModel,
    TransactionStatus, TransactionUpdateRequest,
};
use crate::repositories::redis_base::RedisRepository;
use crate::repositories::{
    BatchDeleteResult, BatchRetrievalResult, IdempotencyRecord, PaginatedResult, Repository,
    TransactionDeleteRequest, TransactionRepository,
};
use crate::utils::RedisConnections;
use async_trait::async_trait;
use chrono::Utc;
use redis::{AsyncCommands, Script};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;
use tracing::{debug, error, info, warn};

#[cfg(test)]
thread_local! {
    static DISCARD_PATCH_REPLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_PATCH_INDEXES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

const RELAYER_PREFIX: &str = "relayer";
const TX_PREFIX: &str = "tx";
const STATUS_PREFIX: &str = "status";
const STATUS_SORTED_PREFIX: &str = "status_sorted";
const NONCE_PREFIX: &str = "nonce";
const IDEMPOTENCY_PREFIX: &str = "idempotency";
const TX_TO_RELAYER_PREFIX: &str = "tx_to_relayer";
const RELAYER_LIST_KEY: &str = "relayer_list";
const TX_BY_CREATED_AT_PREFIX: &str = "tx_by_created_at";
const STALE_INDEX_MIN_AGE_SECS: i64 = 3600;
const STALE_INDEX_PAGE_SIZE: usize = 100;
const MAX_STALE_INDEX_RECONCILE_ITERATIONS_PER_STATUS: u32 = 1500;
const NON_FINAL_STATUS_INDEXES: &[TransactionStatus] = &[
    TransactionStatus::Pending,
    TransactionStatus::Sent,
    TransactionStatus::Submitted,
    TransactionStatus::Mined,
];

/// How `reconcile_status_index` repairs a stale entry for a given index.
#[derive(Clone, Copy, PartialEq)]
enum ReconcileMode {
    /// Non-final index: promote finalized transactions into their final index
    /// and leave active (still non-final) mismatches for finalization to repair.
    Promote,
    /// Final index: only purge entries whose body is gone. A present body is
    /// authoritative, so it is left untouched (cross-final mismatches self-heal
    /// at cleanup). Never re-adds an entry to another index.
    PurgeOrphans,
}

#[derive(Clone)]
pub struct RedisTransactionRepository {
    pub connections: Arc<RedisConnections>,
    pub key_prefix: String,
}

impl RedisRepository for RedisTransactionRepository {}

impl RedisTransactionRepository {
    async fn apply_patch(
        &self,
        tx_id: String,
        update: TransactionUpdateRequest,
        expected_version: Option<u64>,
    ) -> Result<TransactionRepoModel, RepositoryError> {
        // Serialize only the non-None fields as a JSON patch.
        let patch_json = serde_json::to_string(&update).map_err(|e| {
            RepositoryError::InvalidData(format!("Failed to serialize update patch: {e}"))
        })?;

        // If the update sets a final status, compute delete_at in Rust (depends on server config)
        // and include it in the patch so the Lua script applies it atomically.
        let delete_at_value = if let Some(ref status) = update.status {
            if FINAL_TRANSACTION_STATUSES.contains(status) {
                let expiration_hours = ServerConfig::get_transaction_expiration_hours();
                let seconds = (expiration_hours * 3600.0) as i64;
                let delete_time = Utc::now() + chrono::Duration::seconds(seconds);
                Some(delete_time.to_rfc3339())
            } else {
                None
            }
        } else {
            None
        };
        let delete_at_arg = delete_at_value.as_deref().unwrap_or("");
        // The Lua script only decodes ARGV[5] on a status change, so skip
        // building the metadata for non-status patches.
        let index_metadata_json = if update.status.is_some() {
            self.partial_update_index_metadata(&tx_id, &update)?
        } else {
            String::new()
        };

        let (lookup_key, key_prefix, key_suffix) = self.tx_key_parts(&tx_id);

        // Lua script: atomically applies a JSON patch to the stored transaction.
        // Guards: rejects status changes on already-finalized transactions.
        // Returns a two-element array {old_json, new_json} so Rust has the full
        // pre-update state for index cleanup and metrics.
        // Returns false if tx not found.
        let patch_script = Script::new(
            r#"
            local relayer_id = redis.call('GET', KEYS[1])
            if not relayer_id then return false end

            local tx_key = ARGV[1] .. relayer_id .. ARGV[2]
            local current = redis.call('GET', tx_key)
            if not current then return false end

            local tx = cjson.decode(current)
            local patch = cjson.decode(ARGV[3])
            if ARGV[6] ~= '' and (tx["version"] or 0) ~= tonumber(ARGV[6]) then
                -- A retry after a lost reply finds its own write as the latest one.
                if tx["write_token"] == ARGV[7] then return {current, current} end
                return {current}
            end

            -- Guard: reject status changes on finalized transactions.
            -- A stale worker must not resurrect a tx that another worker
            -- already moved to a terminal state.
            local final_states = {confirmed=true, failed=true, expired=true, canceled=true}
            if final_states[tx["status"]] and patch["status"] then
                return {current, current}
            end

            local old_snapshot = current
            local old_status = tx["status"]

            -- lua-cjson cannot distinguish empty Lua tables from empty
            -- arrays, so a decode/encode round-trip turns [] into {}.
            -- Record which keys held [] in the stored doc and the patch
            -- so we can restore them after cjson.encode.
            -- NOTE: this relies on each array-typed field having a unique key
            -- name across the entire JSON document (including nested objects).
            -- If the model ever introduces duplicate key names at different
            -- nesting levels (e.g. metadata.hashes), the gsub below could
            -- restore the wrong occurrence.
            local empty_arrs = {}
            for k in string.gmatch(current, '"([^"]+)"%s*:%s*%[%s*%]') do
                empty_arrs[k] = true
            end
            for k in string.gmatch(ARGV[3], '"([^"]+)"%s*:%s*%[%s*%]') do
                empty_arrs[k] = true
            end

            -- Read the old nonce before the patch replaces network_data.
            local function evm_nonce(data)
                if data and data["network_data"] == "Evm" then return data["data"]["nonce"] end
            end
            local old_nonce = evm_nonce(tx["network_data"])

            -- Breaker counters are written only by their own scripts, which do
            -- not bump the version. Keep the stored values so a metadata patch
            -- built from an older snapshot cannot roll them back.
            local kept_cf, kept_tf = 0, 0
            if type(tx["metadata"]) == 'table' then
                kept_cf = tx["metadata"]["consecutive_failures"] or 0
                kept_tf = tx["metadata"]["total_failures"] or 0
            end

            for k, v in pairs(patch) do
                tx[k] = v
            end

            if type(patch["metadata"]) == 'table' then
                tx["metadata"]["consecutive_failures"] = kept_cf
                tx["metadata"]["total_failures"] = kept_tf
            end

            -- Apply delete_at if transitioning to a final state and not already set
            if ARGV[4] ~= '' and (not tx["delete_at"] or tx["delete_at"] == cjson.null) then
                tx["delete_at"] = ARGV[4]
            end

            tx["version"] = (tx["version"] or 0) + 1
            tx["write_token"] = ARGV[7]
            local updated = cjson.encode(tx)
            local new_status = tx["status"]

            -- Restore empty arrays that cjson.encode converted to {}
            for k, _ in pairs(empty_arrs) do
                updated = string.gsub(
                    updated, '"'..k..'"%s*:%s*{}', '"'..k..'":[]', 1
                )
            end

            local index_meta = nil
            if patch["status"] and new_status ~= old_status then
                index_meta = cjson.decode(ARGV[5])
            end

            -- Persist nonce ownership with the body, including after a lost reply.
            local new_nonce = evm_nonce(tx["network_data"])
            local nonce_prefix = ARGV[1] .. relayer_id .. ':nonce:'
            if old_nonce and old_nonce ~= cjson.null and old_nonce ~= new_nonce then
                redis.call('DEL', nonce_prefix .. string.format('%.0f', old_nonce))
            end
            if new_nonce and new_nonce ~= cjson.null then
                redis.call('SET', nonce_prefix .. string.format('%.0f', new_nonce), tx["id"])
            end

            redis.call('SET', tx_key, updated)

            if index_meta then
                local tx_id = index_meta["tx_id"]
                local new_status_sorted_suffix = index_meta["sorted"][new_status]
                local old_status_sorted_suffix = index_meta["sorted"][old_status]
                local old_status_legacy_suffix = index_meta["legacy"][old_status]

                if new_status_sorted_suffix then
                    local score = nil
                    if new_status == "confirmed" and index_meta["confirmed_score"] ~= "" then
                        score = index_meta["confirmed_score"]
                    else
                        local created_key = ARGV[1] .. relayer_id .. index_meta["created_key_suffix"]
                        score = redis.call('ZSCORE', created_key, tx_id)
                        if not score then score = 0 end
                    end

                    redis.call('ZADD', ARGV[1] .. relayer_id .. new_status_sorted_suffix, score, tx_id)
                end

                if old_status_sorted_suffix then
                    redis.call('ZREM', ARGV[1] .. relayer_id .. old_status_sorted_suffix, tx_id)
                end
                if old_status_legacy_suffix then
                    redis.call('SREM', ARGV[1] .. relayer_id .. old_status_legacy_suffix, tx_id)
                end

                if final_states[new_status] then
                    for _, status in ipairs(index_meta["nonfinal"]) do
                        local sorted_suffix = index_meta["sorted"][status]
                        local legacy_suffix = index_meta["legacy"][status]
                        if sorted_suffix then
                            redis.call('ZREM', ARGV[1] .. relayer_id .. sorted_suffix, tx_id)
                        end
                        if legacy_suffix then
                            redis.call('SREM', ARGV[1] .. relayer_id .. legacy_suffix, tx_id)
                        end
                    end
                end
            end

            return {old_snapshot, updated}
            "#,
        );

        let expected_arg = expected_version.map(|v| v.to_string()).unwrap_or_default();
        // Stored with the write; the script retry uses it to recognise its own write.
        let write_token = uuid::Uuid::new_v4().to_string();
        let result: Option<Vec<String>> = self
            .run_script_with_retry_vec(
                &patch_script,
                &lookup_key,
                &key_prefix,
                &key_suffix,
                &[
                    &patch_json,
                    delete_at_arg,
                    &index_metadata_json,
                    &expected_arg,
                    &write_token,
                ],
                "partial_update",
            )
            .await?;

        let parts = result.ok_or_else(|| {
            RepositoryError::NotFound(format!("Transaction with ID {tx_id} not found"))
        })?;

        if parts.len() == 1 {
            return Err(RepositoryError::ConcurrentUpdateConflict(tx_id));
        }
        if parts.len() != 2 {
            return Err(RepositoryError::UnexpectedError(format!(
                "partial_update script returned {} elements, expected 2",
                parts.len()
            )));
        }

        let old_json = &parts[0];
        let new_json = &parts[1];

        let original_tx =
            self.deserialize_entity::<TransactionRepoModel>(old_json, &tx_id, "transaction")?;
        let updated_tx =
            self.deserialize_entity::<TransactionRepoModel>(new_json, &tx_id, "transaction")?;

        if old_json == new_json {
            return Ok(updated_tx);
        }

        // Refresh the relayer list and created_at indexes. The Lua script above
        // already wrote the status sets and the nonce key with the body, so
        // they are left out: a late pipeline must not restore an old owner.
        #[cfg(test)]
        let inject = FAIL_PATCH_INDEXES.with(|flag| flag.replace(false));
        #[cfg(not(test))]
        let inject = false;
        let indexed = if inject {
            Err(RepositoryError::ConnectionError("injected".into()))
        } else {
            self.update_indexes(&updated_tx, Some(&original_tx), false)
                .await
        };
        // The script already wrote the body, status sets and nonce key, and
        // create wrote the rest. Report the applied write: a caller that sees
        // an error stops, and a release write would then skip its send.
        if let Err(e) = indexed {
            warn!(
                tx_id = %tx_id,
                error = %e,
                "patch applied but index refresh failed; returning the applied write"
            );
        }

        debug!(tx_id = %tx_id, "successfully updated transaction via patch");

        // Track metrics only when the persisted status actually changed.
        // The Lua script may silently reject a status patch on already-final
        // transactions, so we compare the deserialized before/after states.
        if original_tx.status != updated_tx.status {
            self.track_status_change_metrics(
                &original_tx,
                &updated_tx,
                &original_tx.status,
                &updated_tx.status,
            );
        }

        Ok(updated_tx)
    }

    pub fn new(
        connections: Arc<RedisConnections>,
        key_prefix: String,
    ) -> Result<Self, RepositoryError> {
        if key_prefix.is_empty() {
            return Err(RepositoryError::InvalidData(
                "Redis key prefix cannot be empty".to_string(),
            ));
        }

        Ok(Self {
            connections,
            key_prefix,
        })
    }

    /// Generate key for transaction data: relayer:{relayer_id}:tx:{tx_id}
    fn tx_key(&self, relayer_id: &str, tx_id: &str) -> String {
        format!(
            "{}:{}:{}:{}:{}",
            self.key_prefix, RELAYER_PREFIX, relayer_id, TX_PREFIX, tx_id
        )
    }

    /// Generate key for reverse lookup: tx_to_relayer:{tx_id}
    fn tx_to_relayer_key(&self, tx_id: &str) -> String {
        format!(
            "{}:{}:{}:{}",
            self.key_prefix, RELAYER_PREFIX, TX_TO_RELAYER_PREFIX, tx_id
        )
    }

    /// Generate key for relayer status index (legacy SET): relayer:{relayer_id}:status:{status}
    fn relayer_status_key(&self, relayer_id: &str, status: &TransactionStatus) -> String {
        format!(
            "{}:{}:{}{}",
            self.key_prefix,
            RELAYER_PREFIX,
            relayer_id,
            Self::relayer_status_key_suffix(status)
        )
    }

    /// Generate key for relayer status sorted index (SORTED SET): relayer:{relayer_id}:status_sorted:{status}
    /// Score is created_at timestamp in milliseconds for efficient ordering.
    fn relayer_status_sorted_key(&self, relayer_id: &str, status: &TransactionStatus) -> String {
        format!(
            "{}:{}:{}{}",
            self.key_prefix,
            RELAYER_PREFIX,
            relayer_id,
            Self::relayer_status_sorted_key_suffix(status)
        )
    }

    fn relayer_status_key_suffix(status: &TransactionStatus) -> String {
        format!(":{STATUS_PREFIX}:{status}")
    }

    fn relayer_status_sorted_key_suffix(status: &TransactionStatus) -> String {
        format!(":{STATUS_SORTED_PREFIX}:{status}")
    }

    /// Generate key for relayer nonce index: relayer:{relayer_id}:nonce:{nonce}
    fn relayer_nonce_key(&self, relayer_id: &str, nonce: u64) -> String {
        format!(
            "{}:{}:{}:{}:{}",
            self.key_prefix, RELAYER_PREFIX, relayer_id, NONCE_PREFIX, nonce
        )
    }

    /// Generate key for relayer idempotency entry:
    /// relayer:{relayer_id}:idempotency:{key}
    fn relayer_idempotency_key(&self, relayer_id: &str, key: &str) -> String {
        format!(
            "{}:{}:{}:{}:{}",
            self.key_prefix, RELAYER_PREFIX, relayer_id, IDEMPOTENCY_PREFIX, key
        )
    }

    /// Generate key for relayer list: relayer_list (set of all relayer IDs)
    fn relayer_list_key(&self) -> String {
        format!("{}:{}", self.key_prefix, RELAYER_LIST_KEY)
    }

    /// Generate key for relayer's sorted set by created_at: relayer:{relayer_id}:tx_by_created_at
    fn relayer_tx_by_created_at_key(&self, relayer_id: &str) -> String {
        format!(
            "{}:{}:{}{}",
            self.key_prefix,
            RELAYER_PREFIX,
            relayer_id,
            Self::relayer_tx_by_created_at_key_suffix()
        )
    }

    fn relayer_tx_by_created_at_key_suffix() -> String {
        format!(":{TX_BY_CREATED_AT_PREFIX}")
    }

    /// Returns the components needed for Lua scripts to resolve a tx key from
    /// only the tx_id: (tx_to_relayer lookup key, key prefix, key suffix).
    /// The Lua script does: `GET KEYS[1]` to get the relayer_id, then
    /// constructs the tx key as `ARGV[1] .. relayer_id .. ARGV[2]`.
    fn tx_key_parts(&self, tx_id: &str) -> (String, String, String) {
        let lookup_key = self.tx_to_relayer_key(tx_id);
        let key_prefix = format!("{}:{}:", self.key_prefix, RELAYER_PREFIX);
        let key_suffix = format!(":{TX_PREFIX}:{tx_id}");
        (lookup_key, key_prefix, key_suffix)
    }

    /// Like [`Repository::get_by_id`], but reading through the given pool.
    /// Callers that need read-your-writes consistency pass the primary pool.
    async fn get_by_id_on(
        &self,
        pool: &Arc<deadpool_redis::Pool>,
        id: String,
        context: &str,
    ) -> Result<TransactionRepoModel, RepositoryError> {
        if id.is_empty() {
            return Err(RepositoryError::InvalidData(
                "Transaction ID cannot be empty".to_string(),
            ));
        }

        let mut conn = self.get_connection(pool, context).await?;
        debug!(tx_id = %id, "fetching transaction");

        let reverse_key = self.tx_to_relayer_key(&id);
        let relayer_id: Option<String> = conn
            .get(&reverse_key)
            .await
            .map_err(|e| self.map_redis_error(e, "get_transaction_reverse_lookup"))?;

        let relayer_id = match relayer_id {
            Some(relayer_id) => relayer_id,
            None => {
                debug!(tx_id = %id, "transaction not found (no reverse lookup)");
                return Err(RepositoryError::NotFound(format!(
                    "Transaction with ID {id} not found"
                )));
            }
        };

        let key = self.tx_key(&relayer_id, &id);
        let value: Option<String> = conn
            .get(&key)
            .await
            .map_err(|e| self.map_redis_error(e, "get_transaction_by_id"))?;

        match value {
            Some(json) => {
                let tx =
                    self.deserialize_entity::<TransactionRepoModel>(&json, &id, "transaction")?;
                debug!(tx_id = %id, "successfully fetched transaction");
                Ok(tx)
            }
            None => {
                debug!(tx_id = %id, "transaction not found");
                Err(RepositoryError::NotFound(format!(
                    "Transaction with ID {id} not found"
                )))
            }
        }
    }

    /// Like [`TransactionRepository::find_by_nonce`], but reading through the given pool.
    async fn find_by_nonce_on(
        &self,
        pool: &Arc<deadpool_redis::Pool>,
        relayer_id: &str,
        nonce: u64,
        context: &str,
    ) -> Result<Option<TransactionRepoModel>, RepositoryError> {
        let mut conn = self.get_connection(pool, context).await?;
        let nonce_key = self.relayer_nonce_key(relayer_id, nonce);

        // Get transaction ID with this nonce for this relayer (should be single value)
        let tx_id: Option<String> = conn
            .get(nonce_key)
            .await
            .map_err(|e| self.map_redis_error(e, context))?;
        // Release before the nested lookup takes a connection from the same pool.
        drop(conn);

        match tx_id {
            Some(tx_id) => match self.get_by_id_on(pool, tx_id, context).await {
                Ok(tx) => Ok(Some(tx)),
                Err(RepositoryError::NotFound(_)) => {
                    // Transaction was deleted but index wasn't cleaned up
                    warn!(relayer_id = %relayer_id, nonce = %nonce, "stale nonce index found for relayer");
                    Ok(None)
                }
                Err(e) => Err(e),
            },
            None => Ok(None),
        }
    }

    /// Executes an atomic Lua script with retry/backoff for transient Redis failures.
    ///
    /// Every script receives `KEYS[1]` = tx_to_relayer lookup key and
    /// `ARGV[1..2]` = key prefix/suffix. `extra_args` are appended as `ARGV[3..]`.
    /// The script must return the (possibly updated) JSON string or `false` for
    /// not-found.
    async fn run_atomic_script(
        &self,
        lua: &str,
        tx_id: &str,
        extra_args: &[&str],
        op_name: &str,
    ) -> Result<TransactionRepoModel, RepositoryError> {
        const MAX_RETRIES: u32 = 3;
        const BASE_BACKOFF_MS: u64 = 100;

        let (lookup_key, key_prefix, key_suffix) = self.tx_key_parts(tx_id);
        let script = Script::new(lua);
        let mut last_error = None;

        for attempt in 0..MAX_RETRIES {
            let backoff = BASE_BACKOFF_MS * 2u64.pow(attempt);

            let mut conn = match self
                .get_connection(self.connections.primary(), op_name)
                .await
            {
                Ok(conn) => conn,
                Err(e) => {
                    last_error = Some(e);
                    if attempt < MAX_RETRIES - 1 {
                        warn!(tx_id = %tx_id, attempt, op = %op_name, "connection failed, retrying");
                        tokio::time::sleep(tokio::time::Duration::from_millis(backoff)).await;
                        continue;
                    }
                    return Err(last_error.unwrap());
                }
            };

            let mut invocation = script.prepare_invoke();
            invocation
                .key(&lookup_key)
                .arg(&key_prefix)
                .arg(&key_suffix);
            for arg in extra_args {
                invocation.arg(*arg);
            }

            match invocation.invoke_async::<Option<String>>(&mut conn).await {
                Ok(result) => {
                    let json = result.ok_or_else(|| {
                        RepositoryError::NotFound(format!("Transaction with ID {tx_id} not found"))
                    })?;
                    return self.deserialize_entity::<TransactionRepoModel>(
                        &json,
                        tx_id,
                        "transaction",
                    );
                }
                Err(e) => {
                    last_error = Some(self.map_redis_error(e, op_name));
                    if attempt < MAX_RETRIES - 1 {
                        warn!(
                            tx_id = %tx_id, attempt, op = %op_name,
                            "atomic script failed, retrying"
                        );
                        tokio::time::sleep(tokio::time::Duration::from_millis(backoff)).await;
                        continue;
                    }
                    return Err(last_error.unwrap());
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            RepositoryError::UnexpectedError(format!("retry loop exhausted for {op_name}"))
        }))
    }

    /// Executes a Lua script with retry/backoff, returning a Vec<String> result
    /// (for scripts that return Lua tables / multi-bulk replies).
    /// Returns `Ok(None)` when the script returns `false`.
    async fn run_script_with_retry_vec(
        &self,
        script: &Script,
        lookup_key: &str,
        key_prefix: &str,
        key_suffix: &str,
        extra_args: &[&str],
        op_name: &str,
    ) -> Result<Option<Vec<String>>, RepositoryError> {
        const MAX_RETRIES: u32 = 3;
        const BASE_BACKOFF_MS: u64 = 100;

        #[cfg(test)]
        let mut discard_reply = DISCARD_PATCH_REPLY.with(|flag| flag.replace(false));
        let mut last_error = None;

        for attempt in 0..MAX_RETRIES {
            let backoff = BASE_BACKOFF_MS * 2u64.pow(attempt);

            let mut conn = match self
                .get_connection(self.connections.primary(), op_name)
                .await
            {
                Ok(conn) => conn,
                Err(e) => {
                    last_error = Some(e);
                    if attempt < MAX_RETRIES - 1 {
                        warn!(op = %op_name, attempt, "connection failed, retrying");
                        tokio::time::sleep(tokio::time::Duration::from_millis(backoff)).await;
                        continue;
                    }
                    return Err(last_error.unwrap());
                }
            };

            let mut invocation = script.prepare_invoke();
            invocation.key(lookup_key).arg(key_prefix).arg(key_suffix);
            for arg in extra_args {
                invocation.arg(*arg);
            }

            // Redis returns `false` from Lua as a Nil bulk reply, which
            // redis-rs maps to `None` for `Option<Vec<String>>`.
            match invocation
                .invoke_async::<Option<Vec<String>>>(&mut conn)
                .await
            {
                Ok(result) => {
                    #[cfg(test)]
                    if discard_reply {
                        discard_reply = false;
                        continue;
                    }
                    return Ok(result);
                }
                Err(e) => {
                    last_error = Some(self.map_redis_error(e, op_name));
                    if attempt < MAX_RETRIES - 1 {
                        warn!(op = %op_name, attempt, "script failed, retrying");
                        tokio::time::sleep(tokio::time::Duration::from_millis(backoff)).await;
                        continue;
                    }
                    return Err(last_error.unwrap());
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            RepositoryError::UnexpectedError(format!("retry loop exhausted for {op_name}"))
        }))
    }

    /// Parse timestamp string to score for sorted set (milliseconds since epoch)
    fn timestamp_to_score(&self, timestamp: &str) -> f64 {
        chrono::DateTime::parse_from_rfc3339(timestamp)
            .map(|dt| dt.timestamp_millis() as f64)
            .unwrap_or_else(|_| {
                warn!(timestamp = %timestamp, "failed to parse timestamp, using 0");
                0.0
            })
    }

    /// Compute the appropriate score for a transaction's status sorted set.
    /// - For Confirmed status: use confirmed_at (on-chain confirmation order)
    /// - For all other statuses: use created_at (queue/processing order)
    fn status_sorted_score(&self, tx: &TransactionRepoModel) -> f64 {
        if tx.status == TransactionStatus::Confirmed {
            // For Confirmed, prefer confirmed_at for accurate on-chain ordering
            if let Some(ref confirmed_at) = tx.confirmed_at {
                return self.timestamp_to_score(confirmed_at);
            }
            // Fallback to created_at if confirmed_at not set (shouldn't happen)
            warn!(tx_id = %tx.id, "Confirmed transaction missing confirmed_at, using created_at");
        }
        self.timestamp_to_score(&tx.created_at)
    }

    fn status_json_key(status: &TransactionStatus) -> Result<String, RepositoryError> {
        let value = serde_json::to_value(status).map_err(|e| {
            RepositoryError::InvalidData(format!("Failed to serialize transaction status: {e}"))
        })?;

        value.as_str().map(str::to_string).ok_or_else(|| {
            RepositoryError::InvalidData("Transaction status serialized as non-string".to_string())
        })
    }

    fn partial_update_index_metadata(
        &self,
        tx_id: &str,
        update: &TransactionUpdateRequest,
    ) -> Result<String, RepositoryError> {
        let mut sorted_suffixes = serde_json::Map::new();
        let mut legacy_suffixes = serde_json::Map::new();

        for status in ALL_TRANSACTION_STATUSES {
            let status_key = Self::status_json_key(status)?;
            sorted_suffixes.insert(
                status_key.clone(),
                serde_json::Value::String(Self::relayer_status_sorted_key_suffix(status)),
            );
            legacy_suffixes.insert(
                status_key,
                serde_json::Value::String(Self::relayer_status_key_suffix(status)),
            );
        }

        let nonfinal_statuses = NON_FINAL_STATUS_INDEXES
            .iter()
            .map(Self::status_json_key)
            .collect::<Result<Vec<_>, _>>()?;

        let confirmed_score = if update.status.as_ref() == Some(&TransactionStatus::Confirmed) {
            update
                .confirmed_at
                .as_deref()
                .map(|confirmed_at| self.timestamp_to_score(confirmed_at).to_string())
                .unwrap_or_default()
        } else {
            String::new()
        };

        serde_json::to_string(&serde_json::json!({
            "sorted": sorted_suffixes,
            "legacy": legacy_suffixes,
            "nonfinal": nonfinal_statuses,
            "created_key_suffix": Self::relayer_tx_by_created_at_key_suffix(),
            "confirmed_score": confirmed_score,
            "tx_id": tx_id,
        }))
        .map_err(|e| {
            RepositoryError::InvalidData(format!(
                "Failed to serialize partial update index metadata: {e}"
            ))
        })
    }

    async fn reconcile_status_index(
        &self,
        relayer_id: &str,
        index_status: &TransactionStatus,
        cutoff_ms: i64,
        mode: ReconcileMode,
    ) -> Result<usize, RepositoryError> {
        let sorted_key = self.relayer_status_sorted_key(relayer_id, index_status);
        let legacy_key = self.relayer_status_key(relayer_id, index_status);
        let mut offset = 0usize;
        let mut total_repaired = 0usize;
        let mut iterations = 0u32;

        loop {
            if iterations >= MAX_STALE_INDEX_RECONCILE_ITERATIONS_PER_STATUS {
                warn!(
                    relayer_id = %relayer_id,
                    status = %index_status,
                    iterations,
                    total_repaired,
                    "reached max stale status-index reconciliation iterations, stopping"
                );
                break;
            }
            iterations += 1;

            let ids: Vec<String> = {
                let mut conn = self
                    .get_connection(
                        self.connections.primary(),
                        "reconcile_stale_status_indexes_scan",
                    )
                    .await?;

                redis::cmd("ZRANGEBYSCORE")
                    .arg(&sorted_key)
                    .arg("-inf")
                    .arg(cutoff_ms)
                    .arg("LIMIT")
                    .arg(offset)
                    .arg(STALE_INDEX_PAGE_SIZE)
                    .query_async(&mut conn)
                    .await
                    .map_err(|e| self.map_redis_error(e, "reconcile_stale_status_indexes_scan"))?
            };

            if ids.is_empty() {
                break;
            }

            let batch = self.get_transactions_by_ids(&ids).await?;
            let failed_ids: HashSet<&str> = batch.failed_ids.iter().map(String::as_str).collect();
            let transactions_by_id: HashMap<&str, &TransactionRepoModel> = batch
                .results
                .iter()
                .map(|tx| (tx.id.as_str(), tx))
                .collect();

            let mut pipe = redis::pipe();
            pipe.atomic();
            let mut repaired_on_page = 0usize;

            for tx_id in &ids {
                if failed_ids.contains(tx_id.as_str()) {
                    pipe.zrem(&sorted_key, tx_id);
                    pipe.srem(&legacy_key, tx_id);
                    repaired_on_page += 1;
                    continue;
                }

                // Final indexes are terminal: a present body is authoritative.
                // Body-less orphans are already removed by the arm above; a
                // cross-final mismatch self-heals at cleanup, so never promote
                // (zadd) here — that is the very race this sweep guards against.
                if mode == ReconcileMode::PurgeOrphans {
                    continue;
                }

                let Some(tx) = transactions_by_id.get(tx_id.as_str()) else {
                    warn!(
                        relayer_id = %relayer_id,
                        status = %index_status,
                        tx_id = %tx_id,
                        "transaction body could not be reconciled from stale status index"
                    );
                    continue;
                };

                if FINAL_TRANSACTION_STATUSES.contains(&tx.status) && tx.status != *index_status {
                    let final_status_key =
                        self.relayer_status_sorted_key(&tx.relayer_id, &tx.status);
                    let final_status_score = self.status_sorted_score(tx);

                    pipe.zrem(&sorted_key, tx_id);
                    pipe.srem(&legacy_key, tx_id);
                    pipe.zadd(&final_status_key, tx_id, final_status_score);
                    repaired_on_page += 1;
                } else if tx.status != *index_status {
                    // Non-final mismatches may be active transitions; finalization
                    // is the durable repair point, so do not move them here.
                    warn!(
                        relayer_id = %relayer_id,
                        index_status = %index_status,
                        body_status = %tx.status,
                        tx_id = %tx_id,
                        "skipping non-final transaction status-index mismatch"
                    );
                }
            }

            if repaired_on_page > 0 {
                let mut conn = self
                    .get_connection(
                        self.connections.primary(),
                        "reconcile_stale_status_indexes_update",
                    )
                    .await?;
                pipe.query_async::<()>(&mut conn).await.map_err(|e| {
                    self.map_redis_error(e, "reconcile_stale_status_indexes_update")
                })?;
                total_repaired += repaired_on_page;
            } else {
                offset += ids.len();
            }
        }

        Ok(total_repaired)
    }

    /// Batch fetch transactions by IDs using reverse lookup
    async fn get_transactions_by_ids(
        &self,
        ids: &[String],
    ) -> Result<BatchRetrievalResult<TransactionRepoModel>, RepositoryError> {
        self.get_transactions_by_ids_on(self.connections.reader(), ids)
            .await
    }

    /// Like [`Self::get_transactions_by_ids`], but reading through the given pool.
    /// Recovery paths pass the primary pool for read-your-writes consistency.
    async fn get_transactions_by_ids_on(
        &self,
        pool: &Arc<deadpool_redis::Pool>,
        ids: &[String],
    ) -> Result<BatchRetrievalResult<TransactionRepoModel>, RepositoryError> {
        if ids.is_empty() {
            debug!("no transaction IDs provided for batch fetch");
            return Ok(BatchRetrievalResult {
                results: vec![],
                failed_ids: vec![],
            });
        }

        let mut conn = self
            .get_connection(pool, "batch_fetch_transactions")
            .await?;

        let reverse_keys: Vec<String> = ids.iter().map(|id| self.tx_to_relayer_key(id)).collect();

        debug!(count = %ids.len(), "fetching relayer IDs for transactions");

        let relayer_ids: Vec<Option<String>> = conn
            .mget(&reverse_keys)
            .await
            .map_err(|e| self.map_redis_error(e, "batch_fetch_relayer_ids"))?;

        let mut tx_keys = Vec::new();
        let mut valid_ids = Vec::new();
        let mut failed_ids = Vec::new();
        for (i, relayer_id) in relayer_ids.into_iter().enumerate() {
            match relayer_id {
                Some(relayer_id) => {
                    tx_keys.push(self.tx_key(&relayer_id, &ids[i]));
                    valid_ids.push(ids[i].clone());
                }
                None => {
                    warn!(tx_id = %ids[i], "no relayer found for transaction");
                    failed_ids.push(ids[i].clone());
                }
            }
        }

        if tx_keys.is_empty() {
            debug!("no valid transactions found for batch fetch");
            return Ok(BatchRetrievalResult {
                results: vec![],
                failed_ids,
            });
        }

        debug!(count = %tx_keys.len(), "batch fetching transaction data");

        let values: Vec<Option<String>> = conn
            .mget(&tx_keys)
            .await
            .map_err(|e| self.map_redis_error(e, "batch_fetch_transactions"))?;

        let mut transactions = Vec::new();
        let mut failed_count = 0;
        for (i, value) in values.into_iter().enumerate() {
            match value {
                Some(json) => {
                    match self.deserialize_entity::<TransactionRepoModel>(
                        &json,
                        &valid_ids[i],
                        "transaction",
                    ) {
                        Ok(tx) => transactions.push(tx),
                        Err(e) => {
                            failed_count += 1;
                            error!(tx_id = %valid_ids[i], error = %e, "failed to deserialize transaction");
                            // Continue processing other transactions
                        }
                    }
                }
                None => {
                    warn!(tx_id = %valid_ids[i], "transaction not found in batch fetch");
                    failed_ids.push(valid_ids[i].clone());
                }
            }
        }

        if failed_count > 0 {
            warn!(failed_count = %failed_count, total_count = %valid_ids.len(), "failed to deserialize transactions in batch");
        }

        debug!(count = %transactions.len(), "successfully fetched transactions");
        Ok(BatchRetrievalResult {
            results: transactions,
            failed_ids,
        })
    }

    /// Extract nonce from EVM transaction data
    fn extract_nonce(&self, network_data: &NetworkTransactionData) -> Option<u64> {
        match network_data.get_evm_transaction_data() {
            Ok(tx_data) => tx_data.nonce,
            Err(_) => {
                debug!("no EVM transaction data available for nonce extraction");
                None
            }
        }
    }

    /// Ensures the status sorted set exists, migrating from legacy SET if needed.
    ///
    /// This handles the transition from unordered SETs to sorted SETs for status indexing.
    /// If the sorted set is empty but the legacy set has data, it migrates the data
    /// by looking up each transaction's created_at timestamp to compute the score.
    ///
    /// # Concurrency
    /// This function is safe for concurrent calls. If multiple calls race to migrate
    /// the same status set:
    /// - ZADD is idempotent (same member + score = no-op)
    /// - DEL on non-existent key is safe (returns 0)
    /// - After first successful migration, subsequent calls hit the fast path (ZCARD > 0)
    ///
    /// The only downside of concurrent migrations is wasted work, not data corruption.
    ///
    /// Returns the count of items in the sorted set after migration.
    async fn ensure_status_sorted_set(
        &self,
        relayer_id: &str,
        status: &TransactionStatus,
    ) -> Result<u64, RepositoryError> {
        let sorted_key = self.relayer_status_sorted_key(relayer_id, status);
        let legacy_key = self.relayer_status_key(relayer_id, status);

        // Phase 1: Check if migration is needed
        let legacy_ids = {
            let mut conn = self
                .get_connection(self.connections.primary(), "ensure_status_sorted_set_check")
                .await?;

            // Always check if legacy set has data that needs migration
            let legacy_count: u64 = conn
                .scard(&legacy_key)
                .await
                .map_err(|e| self.map_redis_error(e, "ensure_status_sorted_set_scard"))?;

            if legacy_count == 0 {
                // No legacy data to migrate, return current ZSET count
                let sorted_count: u64 = conn
                    .zcard(&sorted_key)
                    .await
                    .map_err(|e| self.map_redis_error(e, "ensure_status_sorted_set_zcard"))?;
                return Ok(sorted_count);
            }

            // Migration needed: get all IDs from legacy set
            debug!(
                relayer_id = %relayer_id,
                status = %status,
                legacy_count = %legacy_count,
                "migrating status set to sorted set"
            );

            let ids: Vec<String> = conn
                .smembers(&legacy_key)
                .await
                .map_err(|e| self.map_redis_error(e, "ensure_status_sorted_set_smembers"))?;

            ids
            // Connection dropped here before nested call to avoid connection doubling
        };

        if legacy_ids.is_empty() {
            return Ok(0);
        }

        // Phase 2: Fetch transactions (uses its own connection internally)
        let transactions = self.get_transactions_by_ids(&legacy_ids).await?;

        // Phase 3: Perform migration with a new connection
        let mut conn = self
            .get_connection(
                self.connections.primary(),
                "ensure_status_sorted_set_migrate",
            )
            .await?;

        if transactions.results.is_empty() {
            // All transactions were stale/deleted, clean up legacy set
            let _: () = conn
                .del(&legacy_key)
                .await
                .map_err(|e| self.map_redis_error(e, "ensure_status_sorted_set_del_stale"))?;
            return Ok(0);
        }

        // Build sorted set entries and migrate atomically
        // Use status-aware scoring: confirmed_at for Confirmed, created_at for others
        let mut pipe = redis::pipe();
        pipe.atomic();

        for tx in &transactions.results {
            let score = self.status_sorted_score(tx);
            pipe.zadd(&sorted_key, &tx.id, score);
        }

        // Delete legacy set after migration
        pipe.del(&legacy_key);

        pipe.query_async::<()>(&mut conn)
            .await
            .map_err(|e| self.map_redis_error(e, "ensure_status_sorted_set_migrate"))?;

        let migrated_count = transactions.results.len() as u64;
        debug!(
            relayer_id = %relayer_id,
            status = %status,
            migrated_count = %migrated_count,
            "completed migration of status set to sorted set"
        );

        Ok(migrated_count)
    }

    /// Update indexes atomically with comprehensive error handling
    ///
    /// `include_status_indexes` must be false when the caller already maintained
    /// the status sorted sets atomically (the partial_update Lua script): replaying
    /// them here from a possibly stale snapshot can race a concurrent transition
    /// and re-add an index entry the other writer just removed.
    async fn update_indexes(
        &self,
        tx: &TransactionRepoModel,
        old_tx: Option<&TransactionRepoModel>,
        // false after a patch: its Lua script owns the status sets and nonce key.
        include_status_indexes: bool,
    ) -> Result<(), RepositoryError> {
        let mut conn = self
            .get_connection(self.connections.primary(), "update_indexes")
            .await?;
        let mut pipe = redis::pipe();
        pipe.atomic();

        debug!(tx_id = %tx.id, "updating indexes for transaction");

        // Add relayer to the global relayer list
        let relayer_list_key = self.relayer_list_key();
        pipe.sadd(&relayer_list_key, &tx.relayer_id);

        // Global tx_by_created_at: always uses created_at for consistent ordering
        let created_at_score = self.timestamp_to_score(&tx.created_at);

        if include_status_indexes {
            // Status sorted set: uses confirmed_at for Confirmed status, created_at for others
            let status_score = self.status_sorted_score(tx);

            // Handle status index updates - write to SORTED SET (new format)
            let new_status_sorted_key = self.relayer_status_sorted_key(&tx.relayer_id, &tx.status);
            pipe.zadd(&new_status_sorted_key, &tx.id, status_score);
            debug!(tx_id = %tx.id, status = %tx.status, score = %status_score, "added transaction to status sorted set");
        }

        if let Some(nonce) = self
            .extract_nonce(&tx.network_data)
            .filter(|_| include_status_indexes)
        {
            let nonce_key = self.relayer_nonce_key(&tx.relayer_id, nonce);
            pipe.set(&nonce_key, &tx.id);
            debug!(tx_id = %tx.id, nonce = %nonce, "added nonce index for transaction");
        }

        // Add to per-relayer sorted set by created_at (for efficient sorted pagination)
        let relayer_sorted_key = self.relayer_tx_by_created_at_key(&tx.relayer_id);
        pipe.zadd(&relayer_sorted_key, &tx.id, created_at_score);
        debug!(tx_id = %tx.id, score = %created_at_score, "added transaction to sorted set by created_at");

        // Remove old indexes if updating
        if let Some(old) = old_tx {
            if include_status_indexes && old.status != tx.status {
                // Remove from old status sorted set (new format)
                let old_status_sorted_key =
                    self.relayer_status_sorted_key(&old.relayer_id, &old.status);
                pipe.zrem(&old_status_sorted_key, &tx.id);

                // Also clean up legacy SET if it exists (for migration cleanup)
                let old_status_legacy_key = self.relayer_status_key(&old.relayer_id, &old.status);
                pipe.srem(&old_status_legacy_key, &tx.id);

                debug!(tx_id = %tx.id, old_status = %old.status, new_status = %tx.status, "removing old status indexes for transaction");
            }

            // Handle nonce index cleanup
            if let Some(old_nonce) = self
                .extract_nonce(&old.network_data)
                .filter(|_| include_status_indexes)
            {
                let new_nonce = self.extract_nonce(&tx.network_data);
                if Some(old_nonce) != new_nonce {
                    let old_nonce_key = self.relayer_nonce_key(&old.relayer_id, old_nonce);
                    pipe.del(&old_nonce_key);
                    debug!(tx_id = %tx.id, old_nonce = %old_nonce, new_nonce = ?new_nonce, "removing old nonce index for transaction");
                }
            }
        }

        // Execute all operations in a single pipeline
        pipe.exec_async(&mut conn).await.map_err(|e| {
            error!(tx_id = %tx.id, error = %e, "index update pipeline failed for transaction");
            self.map_redis_error(e, &format!("update_indexes_for_tx_{}", tx.id))
        })?;

        debug!(tx_id = %tx.id, "successfully updated indexes for transaction");
        Ok(())
    }

    /// Remove all indexes with error recovery
    async fn remove_all_indexes(&self, tx: &TransactionRepoModel) -> Result<(), RepositoryError> {
        let mut conn = self
            .get_connection(self.connections.primary(), "remove_all_indexes")
            .await?;
        let mut pipe = redis::pipe();
        pipe.atomic();

        debug!(tx_id = %tx.id, "removing all indexes for transaction");

        // Remove from ALL possible status indexes to ensure complete cleanup
        // This handles cases where a transaction might be in multiple status sets
        // due to race conditions, partial failures, or bugs
        for status in &[
            TransactionStatus::Canceled,
            TransactionStatus::Pending,
            TransactionStatus::Sent,
            TransactionStatus::Submitted,
            TransactionStatus::Mined,
            TransactionStatus::Confirmed,
            TransactionStatus::Failed,
            TransactionStatus::Expired,
        ] {
            // Remove from sorted status set (new format)
            let status_sorted_key = self.relayer_status_sorted_key(&tx.relayer_id, status);
            pipe.zrem(&status_sorted_key, &tx.id);

            // Remove from legacy status set (for migration cleanup)
            let status_legacy_key = self.relayer_status_key(&tx.relayer_id, status);
            pipe.srem(&status_legacy_key, &tx.id);
        }

        // Remove nonce index if exists
        if let Some(nonce) = self.extract_nonce(&tx.network_data) {
            let nonce_key = self.relayer_nonce_key(&tx.relayer_id, nonce);
            pipe.del(&nonce_key);
            debug!(tx_id = %tx.id, nonce = %nonce, "removing nonce index for transaction");
        }

        // Remove from per-relayer sorted set by created_at
        let relayer_sorted_key = self.relayer_tx_by_created_at_key(&tx.relayer_id);
        pipe.zrem(&relayer_sorted_key, &tx.id);
        debug!(tx_id = %tx.id, "removing transaction from sorted set by created_at");

        // Remove reverse lookup
        let reverse_key = self.tx_to_relayer_key(&tx.id);
        pipe.del(&reverse_key);

        pipe.exec_async(&mut conn).await.map_err(|e| {
            error!(tx_id = %tx.id, error = %e, "index removal failed for transaction");
            self.map_redis_error(e, &format!("remove_indexes_for_tx_{}", tx.id))
        })?;

        debug!(tx_id = %tx.id, "successfully removed all indexes for transaction");
        Ok(())
    }

    /// Track Prometheus metrics when a transaction status changes.
    fn track_status_change_metrics(
        &self,
        _original_tx: &TransactionRepoModel,
        updated_tx: &TransactionRepoModel,
        old_status: &TransactionStatus,
        new_status: &TransactionStatus,
    ) {
        let network_type = format!("{:?}", updated_tx.network_type).to_lowercase();
        let relayer_id = updated_tx.relayer_id.as_str();

        // Track submission (when status changes to Submitted)
        if *old_status != TransactionStatus::Submitted
            && *new_status == TransactionStatus::Submitted
        {
            TRANSACTIONS_SUBMITTED
                .with_label_values(&[relayer_id, &network_type])
                .inc();

            if let Ok(created_time) = chrono::DateTime::parse_from_rfc3339(&updated_tx.created_at) {
                let processing_seconds =
                    (Utc::now() - created_time.with_timezone(&Utc)).num_seconds() as f64;
                TRANSACTION_PROCESSING_TIME
                    .with_label_values(&[relayer_id, &network_type, "creation_to_submission"])
                    .observe(processing_seconds);
            }
        }

        // Track status distribution (update gauge when status changes)
        if old_status != new_status {
            let old_status_str = format!("{old_status:?}").to_lowercase();
            let old_status_gauge = TRANSACTIONS_BY_STATUS.with_label_values(&[
                relayer_id,
                &network_type,
                &old_status_str,
            ]);
            let clamped_value = (old_status_gauge.get() - 1.0).max(0.0);
            old_status_gauge.set(clamped_value);

            let new_status_str = format!("{new_status:?}").to_lowercase();
            TRANSACTIONS_BY_STATUS
                .with_label_values(&[relayer_id, &network_type, &new_status_str])
                .inc();
        }

        // Track metrics for final transaction states
        let was_final = is_final_state(old_status);
        let is_final = is_final_state(new_status);

        if !was_final && is_final {
            let previous_status = format!("{old_status:?}").to_lowercase();
            let meta = updated_tx.metadata.as_ref();
            let had_insufficient_fee = meta.is_some_and(|m| m.insufficient_fee_retries > 0);
            let had_try_again_later = meta.is_some_and(|m| m.try_again_later_retries > 0);

            match new_status {
                TransactionStatus::Confirmed => {
                    TRANSACTIONS_SUCCESS
                        .with_label_values(&[relayer_id, &network_type])
                        .inc();
                    if had_insufficient_fee {
                        TRANSACTIONS_INSUFFICIENT_FEE_SUCCESS
                            .with_label_values(&[relayer_id, &network_type])
                            .inc();
                    }
                    if had_try_again_later {
                        TRANSACTIONS_TRY_AGAIN_LATER_SUCCESS
                            .with_label_values(&[relayer_id, &network_type])
                            .inc();
                    }

                    if let (Some(sent_at_str), Some(confirmed_at_str)) =
                        (&updated_tx.sent_at, &updated_tx.confirmed_at)
                    {
                        if let (Ok(sent_time), Ok(confirmed_time)) = (
                            chrono::DateTime::parse_from_rfc3339(sent_at_str),
                            chrono::DateTime::parse_from_rfc3339(confirmed_at_str),
                        ) {
                            let processing_seconds = (confirmed_time.with_timezone(&Utc)
                                - sent_time.with_timezone(&Utc))
                            .num_seconds()
                                as f64;
                            TRANSACTION_PROCESSING_TIME
                                .with_label_values(&[
                                    relayer_id,
                                    &network_type,
                                    "submission_to_confirmation",
                                ])
                                .observe(processing_seconds);
                        }
                    }

                    if let Ok(created_time) =
                        chrono::DateTime::parse_from_rfc3339(&updated_tx.created_at)
                    {
                        if let Some(confirmed_at_str) = &updated_tx.confirmed_at {
                            if let Ok(confirmed_time) =
                                chrono::DateTime::parse_from_rfc3339(confirmed_at_str)
                            {
                                let processing_seconds = (confirmed_time.with_timezone(&Utc)
                                    - created_time.with_timezone(&Utc))
                                .num_seconds()
                                    as f64;
                                TRANSACTION_PROCESSING_TIME
                                    .with_label_values(&[
                                        relayer_id,
                                        &network_type,
                                        "creation_to_confirmation",
                                    ])
                                    .observe(processing_seconds);
                            }
                        }
                    }
                }
                TransactionStatus::Failed => {
                    let failure_reason = updated_tx
                        .status_reason
                        .as_deref()
                        .map(|reason| {
                            if reason.starts_with("Submission failed:") {
                                "submission_failed"
                            } else if reason.starts_with("Preparation failed:") {
                                "preparation_failed"
                            } else {
                                "failed"
                            }
                        })
                        .unwrap_or("failed");
                    TRANSACTIONS_FAILED
                        .with_label_values(&[
                            relayer_id,
                            &network_type,
                            failure_reason,
                            &previous_status,
                        ])
                        .inc();
                }
                TransactionStatus::Expired => {
                    TRANSACTIONS_FAILED
                        .with_label_values(&[
                            relayer_id,
                            &network_type,
                            "expired",
                            &previous_status,
                        ])
                        .inc();
                }
                TransactionStatus::Canceled => {
                    TRANSACTIONS_FAILED
                        .with_label_values(&[
                            relayer_id,
                            &network_type,
                            "canceled",
                            &previous_status,
                        ])
                        .inc();
                }
                _ => {}
            }

            // Track retry-related failure metrics for all non-success final states
            if *new_status != TransactionStatus::Confirmed {
                if had_insufficient_fee {
                    TRANSACTIONS_INSUFFICIENT_FEE_FAILED
                        .with_label_values(&[relayer_id, &network_type])
                        .inc();
                }
                if had_try_again_later {
                    TRANSACTIONS_TRY_AGAIN_LATER_FAILED
                        .with_label_values(&[relayer_id, &network_type])
                        .inc();
                }
            }
        }
    }
}

impl fmt::Debug for RedisTransactionRepository {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedisTransactionRepository")
            .field("connections", &"<RedisConnections>")
            .field("key_prefix", &self.key_prefix)
            .finish()
    }
}

#[async_trait]
impl Repository<TransactionRepoModel, String> for RedisTransactionRepository {
    async fn create(
        &self,
        entity: TransactionRepoModel,
    ) -> Result<TransactionRepoModel, RepositoryError> {
        if entity.id.is_empty() {
            return Err(RepositoryError::InvalidData(
                "Transaction ID cannot be empty".to_string(),
            ));
        }

        let key = self.tx_key(&entity.relayer_id, &entity.id);
        let reverse_key = self.tx_to_relayer_key(&entity.id);
        let mut conn = self
            .get_connection(self.connections.primary(), "create")
            .await?;

        debug!(tx_id = %entity.id, "creating transaction");

        let value = self.serialize_entity(&entity, |t| &t.id, "transaction")?;

        // Check if transaction already exists by checking reverse lookup
        let existing: Option<String> = conn
            .get(&reverse_key)
            .await
            .map_err(|e| self.map_redis_error(e, "create_transaction_check"))?;

        if existing.is_some() {
            return Err(RepositoryError::ConstraintViolation(format!(
                "Transaction with ID {} already exists",
                entity.id
            )));
        }

        // Use atomic pipeline for consistency
        let mut pipe = redis::pipe();
        pipe.atomic();
        pipe.set(&key, &value);
        pipe.set(&reverse_key, &entity.relayer_id);

        pipe.exec_async(&mut conn)
            .await
            .map_err(|e| self.map_redis_error(e, "create_transaction"))?;
        // Release the connection: update_indexes takes its own, and holding this one while it
        // waits deadlocks when the pool is exhausted.
        drop(conn);

        // Update indexes separately to handle partial failures gracefully
        if let Err(e) = self.update_indexes(&entity, None, true).await {
            error!(tx_id = %entity.id, error = %e, "failed to update indexes for new transaction");
            return Err(e);
        }

        // Track transaction creation metric
        let network_type = format!("{:?}", entity.network_type).to_lowercase();
        let relayer_id = entity.relayer_id.as_str();
        TRANSACTIONS_CREATED
            .with_label_values(&[relayer_id, &network_type])
            .inc();

        // Track initial status distribution (Pending)
        let status = &entity.status;
        let status_str = format!("{status:?}").to_lowercase();
        TRANSACTIONS_BY_STATUS
            .with_label_values(&[relayer_id, &network_type, &status_str])
            .inc();

        debug!(tx_id = %entity.id, "successfully created transaction");
        Ok(entity)
    }

    async fn get_by_id(&self, id: String) -> Result<TransactionRepoModel, RepositoryError> {
        self.get_by_id_on(self.connections.reader(), id, "get_by_id")
            .await
    }

    // Unoptimized implementation of list_paginated. Rarely used. find_by_relayer_id is preferred.
    async fn list_all(&self) -> Result<Vec<TransactionRepoModel>, RepositoryError> {
        let mut conn = self
            .get_connection(self.connections.reader(), "list_all")
            .await?;

        debug!("fetching all transactions sorted by created_at (newest first)");

        // Get all relayer IDs
        let relayer_list_key = self.relayer_list_key();
        let relayer_ids: Vec<String> = conn
            .smembers(&relayer_list_key)
            .await
            .map_err(|e| self.map_redis_error(e, "list_all_relayer_ids"))?;

        debug!(count = %relayer_ids.len(), "found relayers");

        // Collect all transaction IDs from all relayers using their sorted sets
        let mut all_tx_ids = Vec::new();
        for relayer_id in relayer_ids {
            let relayer_sorted_key = self.relayer_tx_by_created_at_key(&relayer_id);
            let tx_ids: Vec<String> = redis::cmd("ZRANGE")
                .arg(&relayer_sorted_key)
                .arg(0)
                .arg(-1)
                .arg("REV")
                .query_async(&mut conn)
                .await
                .map_err(|e| self.map_redis_error(e, "list_all_relayer_sorted"))?;

            all_tx_ids.extend(tx_ids);
        }

        // Release connection before nested call to avoid connection doubling
        drop(conn);

        // Batch fetch all transactions at once
        let batch_result = self.get_transactions_by_ids(&all_tx_ids).await?;
        let mut all_transactions = batch_result.results;

        // Sort all transactions by created_at (newest first)
        all_transactions.sort_by(|a, b| b.created_at.cmp(&a.created_at));

        debug!(count = %all_transactions.len(), "found transactions");
        Ok(all_transactions)
    }

    // Unoptimized implementation of list_paginated. Rarely used. find_by_relayer_id is preferred.
    async fn list_paginated(
        &self,
        query: PaginationQuery,
    ) -> Result<PaginatedResult<TransactionRepoModel>, RepositoryError> {
        if query.per_page == 0 {
            return Err(RepositoryError::InvalidData(
                "per_page must be greater than 0".to_string(),
            ));
        }

        let mut conn = self
            .get_connection(self.connections.reader(), "list_paginated")
            .await?;

        debug!(page = %query.page, per_page = %query.per_page, "fetching paginated transactions sorted by created_at (newest first)");

        // Get all relayer IDs
        let relayer_list_key = self.relayer_list_key();
        let relayer_ids: Vec<String> = conn
            .smembers(&relayer_list_key)
            .await
            .map_err(|e| self.map_redis_error(e, "list_paginated_relayer_ids"))?;

        // Collect all transaction IDs from all relayers using their sorted sets
        let mut all_tx_ids = Vec::new();
        for relayer_id in relayer_ids {
            let relayer_sorted_key = self.relayer_tx_by_created_at_key(&relayer_id);
            let tx_ids: Vec<String> = redis::cmd("ZRANGE")
                .arg(&relayer_sorted_key)
                .arg(0)
                .arg(-1)
                .arg("REV")
                .query_async(&mut conn)
                .await
                .map_err(|e| self.map_redis_error(e, "list_paginated_relayer_sorted"))?;

            all_tx_ids.extend(tx_ids);
        }

        // Release connection before nested call to avoid connection doubling
        drop(conn);

        // Batch fetch all transactions at once
        let batch_result = self.get_transactions_by_ids(&all_tx_ids).await?;
        let mut all_transactions = batch_result.results;

        // Sort all transactions by created_at (newest first)
        all_transactions.sort_by(|a, b| b.created_at.cmp(&a.created_at));

        let total = all_transactions.len() as u64;
        let start = ((query.page - 1) * query.per_page) as usize;
        let end = (start + query.per_page as usize).min(all_transactions.len());

        if start >= all_transactions.len() {
            debug!(page = %query.page, total = %total, "page is beyond available data");
            return Ok(PaginatedResult {
                items: vec![],
                total,
                page: query.page,
                per_page: query.per_page,
            });
        }

        let items = all_transactions[start..end].to_vec();

        debug!(count = %items.len(), page = %query.page, "successfully fetched transactions for page");

        Ok(PaginatedResult {
            items,
            total,
            page: query.page,
            per_page: query.per_page,
        })
    }

    async fn update(
        &self,
        id: String,
        entity: TransactionRepoModel,
    ) -> Result<TransactionRepoModel, RepositoryError> {
        if id.is_empty() {
            return Err(RepositoryError::InvalidData(
                "Transaction ID cannot be empty".to_string(),
            ));
        }

        debug!(tx_id = %id, "updating transaction");

        // Get the old transaction for index cleanup
        let old_tx = self.get_by_id(id.clone()).await?;

        let key = self.tx_key(&entity.relayer_id, &id);
        let mut conn = self
            .get_connection(self.connections.primary(), "update")
            .await?;

        let value = self.serialize_entity(&entity, |t| &t.id, "transaction")?;

        // Update transaction
        let _: () = conn
            .set(&key, value)
            .await
            .map_err(|e| self.map_redis_error(e, "update_transaction"))?;
        // Release the connection before update_indexes takes its own (see create).
        drop(conn);

        // Update indexes
        self.update_indexes(&entity, Some(&old_tx), true).await?;

        debug!(tx_id = %id, "successfully updated transaction");
        Ok(entity)
    }

    async fn delete_by_id(&self, id: String) -> Result<(), RepositoryError> {
        if id.is_empty() {
            return Err(RepositoryError::InvalidData(
                "Transaction ID cannot be empty".to_string(),
            ));
        }

        debug!(tx_id = %id, "deleting transaction");

        // Get transaction first for index cleanup
        let tx = self.get_by_id(id.clone()).await?;

        let key = self.tx_key(&tx.relayer_id, &id);
        let reverse_key = self.tx_to_relayer_key(&id);
        let mut conn = self
            .get_connection(self.connections.primary(), "delete_by_id")
            .await?;

        let mut pipe = redis::pipe();
        pipe.atomic();
        pipe.del(&key);
        pipe.del(&reverse_key);

        pipe.exec_async(&mut conn)
            .await
            .map_err(|e| self.map_redis_error(e, "delete_transaction"))?;
        // Release the connection before remove_all_indexes takes its own (see create).
        drop(conn);

        // Remove indexes (log errors but don't fail the delete)
        if let Err(e) = self.remove_all_indexes(&tx).await {
            error!(tx_id = %id, error = %e, "failed to remove indexes for deleted transaction");
        }

        debug!(tx_id = %id, "successfully deleted transaction");
        Ok(())
    }

    // Unoptimized implementation of count. Rarely used. find_by_relayer_id is preferred.
    async fn count(&self) -> Result<usize, RepositoryError> {
        let mut conn = self
            .get_connection(self.connections.reader(), "count")
            .await?;

        debug!("counting transactions");

        // Get all relayer IDs and sum their sorted set counts
        let relayer_list_key = self.relayer_list_key();
        let relayer_ids: Vec<String> = conn
            .smembers(&relayer_list_key)
            .await
            .map_err(|e| self.map_redis_error(e, "count_relayer_ids"))?;

        let mut total_count = 0usize;
        for relayer_id in relayer_ids {
            let relayer_sorted_key = self.relayer_tx_by_created_at_key(&relayer_id);
            let count: usize = conn
                .zcard(&relayer_sorted_key)
                .await
                .map_err(|e| self.map_redis_error(e, "count_relayer_transactions"))?;
            total_count += count;
        }

        debug!(count = %total_count, "transaction count");
        Ok(total_count)
    }

    async fn has_entries(&self) -> Result<bool, RepositoryError> {
        let mut conn = self
            .get_connection(self.connections.reader(), "has_entries")
            .await?;
        let relayer_list_key = self.relayer_list_key();

        debug!("checking if transaction entries exist");

        let exists: bool = conn
            .exists(&relayer_list_key)
            .await
            .map_err(|e| self.map_redis_error(e, "has_entries_check"))?;

        debug!(exists = %exists, "transaction entries exist");
        Ok(exists)
    }

    async fn drop_all_entries(&self) -> Result<(), RepositoryError> {
        let mut conn = self
            .get_connection(self.connections.primary(), "drop_all_entries")
            .await?;
        let relayer_list_key = self.relayer_list_key();

        debug!("dropping all transaction entries");

        // Get all relayer IDs first
        let relayer_ids: Vec<String> = conn
            .smembers(&relayer_list_key)
            .await
            .map_err(|e| self.map_redis_error(e, "drop_all_entries_get_relayer_ids"))?;

        if relayer_ids.is_empty() {
            debug!("no transaction entries to drop");
            return Ok(());
        }

        // Use pipeline for atomic operations
        let mut pipe = redis::pipe();
        pipe.atomic();

        // Delete all transactions and their indexes for each relayer
        for relayer_id in &relayer_ids {
            // Get all transaction IDs for this relayer
            let pattern = format!(
                "{}:{}:{}:{}:*",
                self.key_prefix, RELAYER_PREFIX, relayer_id, TX_PREFIX
            );
            let mut cursor = 0;
            let mut tx_ids = Vec::new();

            loop {
                let (next_cursor, keys): (u64, Vec<String>) = redis::cmd("SCAN")
                    .cursor_arg(cursor)
                    .arg("MATCH")
                    .arg(&pattern)
                    .query_async(&mut conn)
                    .await
                    .map_err(|e| self.map_redis_error(e, "drop_all_entries_scan"))?;

                // Extract transaction IDs from keys and delete keys
                for key in keys {
                    pipe.del(&key);
                    if let Some(tx_id) = key.split(':').next_back() {
                        tx_ids.push(tx_id.to_string());
                    }
                }

                cursor = next_cursor;
                if cursor == 0 {
                    break;
                }
            }

            // Delete reverse lookup keys and indexes
            for tx_id in tx_ids {
                let reverse_key = self.tx_to_relayer_key(&tx_id);
                pipe.del(&reverse_key);

                // Delete status indexes (we can't know the specific status, so we'll clean up all possible ones)
                // This ensures complete cleanup even if there are orphaned entries
                for status in &[
                    TransactionStatus::Canceled,
                    TransactionStatus::Pending,
                    TransactionStatus::Sent,
                    TransactionStatus::Submitted,
                    TransactionStatus::Mined,
                    TransactionStatus::Confirmed,
                    TransactionStatus::Failed,
                    TransactionStatus::Expired,
                ] {
                    // Remove from sorted status set (new format)
                    let status_sorted_key = self.relayer_status_sorted_key(relayer_id, status);
                    pipe.zrem(&status_sorted_key, &tx_id);

                    // Remove from legacy status set (for migration cleanup)
                    let status_key = self.relayer_status_key(relayer_id, status);
                    pipe.srem(&status_key, &tx_id);
                }
            }

            // Delete the relayer's sorted set by created_at
            let relayer_sorted_key = self.relayer_tx_by_created_at_key(relayer_id);
            pipe.del(&relayer_sorted_key);
        }

        // Delete the relayer list key
        pipe.del(&relayer_list_key);

        pipe.exec_async(&mut conn)
            .await
            .map_err(|e| self.map_redis_error(e, "drop_all_entries_pipeline"))?;

        debug!(count = %relayer_ids.len(), "dropped all transaction entries for relayers");
        Ok(())
    }
}

#[async_trait]
impl TransactionRepository for RedisTransactionRepository {
    async fn get_by_id_on_primary(
        &self,
        id: String,
    ) -> Result<TransactionRepoModel, RepositoryError> {
        self.get_by_id_on(self.connections.primary(), id, "get_by_id_on_primary")
            .await
    }

    async fn find_by_relayer_id(
        &self,
        relayer_id: &str,
        query: PaginationQuery,
    ) -> Result<PaginatedResult<TransactionRepoModel>, RepositoryError> {
        let mut conn = self
            .get_connection(self.connections.reader(), "find_by_relayer_id")
            .await?;

        debug!(relayer_id = %relayer_id, page = %query.page, per_page = %query.per_page, "fetching transactions for relayer sorted by created_at (newest first)");

        let relayer_sorted_key = self.relayer_tx_by_created_at_key(relayer_id);

        // Get total count from relayer's sorted set
        let sorted_set_count: u64 = conn
            .zcard(&relayer_sorted_key)
            .await
            .map_err(|e| self.map_redis_error(e, "find_by_relayer_id_count"))?;

        // If sorted set is empty, return empty result immediately
        // All new transactions are automatically added to the sorted set
        if sorted_set_count == 0 {
            debug!(relayer_id = %relayer_id, "no transactions found for relayer (sorted set is empty)");
            return Ok(PaginatedResult {
                items: vec![],
                total: 0,
                page: query.page,
                per_page: query.per_page,
            });
        }

        let total = sorted_set_count;

        // Calculate pagination range (0-indexed for Redis ZRANGE with REV)
        let start = ((query.page - 1) * query.per_page) as isize;
        let end = start + query.per_page as isize - 1;

        if start as u64 >= total {
            debug!(relayer_id = %relayer_id, page = %query.page, total = %total, "page is beyond available data");
            return Ok(PaginatedResult {
                items: vec![],
                total,
                page: query.page,
                per_page: query.per_page,
            });
        }

        // Get page of transaction IDs from sorted set (newest first using ZRANGE with REV)
        let page_ids: Vec<String> = redis::cmd("ZRANGE")
            .arg(&relayer_sorted_key)
            .arg(start)
            .arg(end)
            .arg("REV")
            .query_async(&mut conn)
            .await
            .map_err(|e| self.map_redis_error(e, "find_by_relayer_id_sorted"))?;

        // Release connection before nested call to avoid connection doubling
        drop(conn);

        let items = self.get_transactions_by_ids(&page_ids).await?;

        debug!(relayer_id = %relayer_id, count = %items.results.len(), page = %query.page, "successfully fetched transactions for relayer");

        Ok(PaginatedResult {
            items: items.results,
            total,
            page: query.page,
            per_page: query.per_page,
        })
    }

    // Unoptimized implementation of find_by_status. Rarely used. find_by_status_paginated is preferred.
    async fn find_by_status(
        &self,
        relayer_id: &str,
        statuses: &[TransactionStatus],
    ) -> Result<Vec<TransactionRepoModel>, RepositoryError> {
        // Ensure all status sorted sets are migrated first (releases connection after each)
        for status in statuses {
            self.ensure_status_sorted_set(relayer_id, status).await?;
        }

        // Read through the primary: this feeds recovery paths (nonce/sequence counter
        // rewinds) that must observe their own just-written resets and freshly persisted
        // transactions — a lagging read replica could hide an active record and let the
        // rewind reclaim a sequence that is still in flight.
        let mut conn = self
            .get_connection(self.connections.primary(), "find_by_status")
            .await?;

        let mut all_ids: Vec<String> = Vec::new();
        for status in statuses {
            // Get IDs from sorted set (already ordered by created_at)
            let sorted_key = self.relayer_status_sorted_key(relayer_id, status);
            let ids: Vec<String> = redis::cmd("ZRANGE")
                .arg(&sorted_key)
                .arg(0)
                .arg(-1)
                .arg("REV") // Newest first
                .query_async(&mut conn)
                .await
                .map_err(|e| self.map_redis_error(e, "find_by_status"))?;

            all_ids.extend(ids);
        }

        // Release connection before nested call to avoid connection doubling
        drop(conn);

        if all_ids.is_empty() {
            return Ok(vec![]);
        }

        // Remove duplicates (can happen if a transaction is in multiple status sets due to partial failures)
        all_ids.sort();
        all_ids.dedup();

        // Fetch all transactions and sort by created_at (newest first); bodies are read
        // from the primary for the same consistency reason as the index scan above
        let mut transactions = self
            .get_transactions_by_ids_on(self.connections.primary(), &all_ids)
            .await?;

        // Sort by created_at descending (newest first)
        transactions
            .results
            .sort_by(|a, b| b.created_at.cmp(&a.created_at));

        Ok(transactions.results)
    }

    async fn find_by_status_paginated(
        &self,
        relayer_id: &str,
        statuses: &[TransactionStatus],
        query: PaginationQuery,
        oldest_first: bool,
    ) -> Result<PaginatedResult<TransactionRepoModel>, RepositoryError> {
        // Ensure all status sorted sets are migrated first (releases connection after each)
        for status in statuses {
            self.ensure_status_sorted_set(relayer_id, status).await?;
        }

        let mut conn = self
            .get_connection(self.connections.reader(), "find_by_status_paginated")
            .await?;

        // For single status, we can paginate directly from the sorted set
        if statuses.len() == 1 {
            let sorted_key = self.relayer_status_sorted_key(relayer_id, &statuses[0]);

            // Get total count
            let total: u64 = conn
                .zcard(&sorted_key)
                .await
                .map_err(|e| self.map_redis_error(e, "find_by_status_paginated_count"))?;

            if total == 0 {
                return Ok(PaginatedResult {
                    items: vec![],
                    total: 0,
                    page: query.page,
                    per_page: query.per_page,
                });
            }

            // Calculate pagination bounds
            let start = ((query.page.saturating_sub(1)) * query.per_page) as isize;
            let end = start + query.per_page as isize - 1;

            // Get page of IDs directly from sorted set
            // REV = newest first (descending), no REV = oldest first (ascending)
            let mut cmd = redis::cmd("ZRANGE");
            cmd.arg(&sorted_key).arg(start).arg(end);
            if !oldest_first {
                cmd.arg("REV");
            }
            let page_ids: Vec<String> = cmd
                .query_async(&mut conn)
                .await
                .map_err(|e| self.map_redis_error(e, "find_by_status_paginated"))?;

            // Release connection before nested call to avoid connection doubling
            drop(conn);

            let transactions = self.get_transactions_by_ids(&page_ids).await?;

            debug!(
                relayer_id = %relayer_id,
                status = %statuses[0],
                total = %total,
                page = %query.page,
                page_size = %transactions.results.len(),
                "fetched paginated transactions by single status"
            );

            return Ok(PaginatedResult {
                items: transactions.results,
                total,
                page: query.page,
                per_page: query.per_page,
            });
        }

        // For multiple statuses, collect all IDs and merge
        let mut all_ids: Vec<(String, f64)> = Vec::new();
        for status in statuses {
            let sorted_key = self.relayer_status_sorted_key(relayer_id, status);

            // Get IDs with scores for proper sorting
            let ids_with_scores: Vec<(String, f64)> = redis::cmd("ZRANGE")
                .arg(&sorted_key)
                .arg(0)
                .arg(-1)
                .arg("WITHSCORES")
                .query_async(&mut conn)
                .await
                .map_err(|e| self.map_redis_error(e, "find_by_status_paginated_multi"))?;

            all_ids.extend(ids_with_scores);
        }

        // Release connection before nested call to avoid connection doubling
        drop(conn);

        // Remove duplicates (keep highest/lowest score based on sort order)
        let mut id_map: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
        for (id, score) in all_ids {
            id_map
                .entry(id)
                .and_modify(|s| {
                    // For oldest_first, keep the lowest score; otherwise keep highest
                    if oldest_first {
                        if score < *s {
                            *s = score
                        }
                    } else if score > *s {
                        *s = score
                    }
                })
                .or_insert(score);
        }

        // Sort by score: descending for newest first, ascending for oldest first
        let mut sorted_ids: Vec<(String, f64)> = id_map.into_iter().collect();
        if oldest_first {
            sorted_ids.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        } else {
            sorted_ids.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        }

        let total = sorted_ids.len() as u64;

        if total == 0 {
            return Ok(PaginatedResult {
                items: vec![],
                total: 0,
                page: query.page,
                per_page: query.per_page,
            });
        }

        // Apply pagination
        let start = ((query.page.saturating_sub(1)) * query.per_page) as usize;
        let page_ids: Vec<String> = sorted_ids
            .into_iter()
            .skip(start)
            .take(query.per_page as usize)
            .map(|(id, _)| id)
            .collect();

        // Fetch only the transactions for this page
        let transactions = self.get_transactions_by_ids(&page_ids).await?;

        debug!(
            relayer_id = %relayer_id,
            total = %total,
            page = %query.page,
            page_size = %transactions.results.len(),
            "fetched paginated transactions by status"
        );

        Ok(PaginatedResult {
            items: transactions.results,
            total,
            page: query.page,
            per_page: query.per_page,
        })
    }

    async fn find_by_status_paginated_filtered(
        &self,
        relayer_id: &str,
        statuses: &[TransactionStatus],
        query: PaginationQuery,
        oldest_first: bool,
        exclude_canceled: bool,
    ) -> Result<PaginatedResult<TransactionRepoModel>, RepositoryError> {
        if !exclude_canceled {
            return self
                .find_by_status_paginated(relayer_id, statuses, query, oldest_first)
                .await;
        }

        // Excluding cancelled-in-progress transactions means removing them BEFORE
        // counting and paginating, which the per-status sorted-set fast path (zcard +
        // ZRANGE) cannot do. So for this listing-only path we load all matching
        // transactions, drop the cancelled ones, then sort/paginate in memory. The hot
        // internal callers use the unfiltered fast method above.
        for status in statuses {
            self.ensure_status_sorted_set(relayer_id, status).await?;
        }

        let mut conn = self
            .get_connection(
                self.connections.reader(),
                "find_by_status_paginated_filtered",
            )
            .await?;

        // Collect all ids (with scores) across the requested statuses.
        let mut all_ids: Vec<(String, f64)> = Vec::new();
        for status in statuses {
            let sorted_key = self.relayer_status_sorted_key(relayer_id, status);
            let ids_with_scores: Vec<(String, f64)> = redis::cmd("ZRANGE")
                .arg(&sorted_key)
                .arg(0)
                .arg(-1)
                .arg("WITHSCORES")
                .query_async(&mut conn)
                .await
                .map_err(|e| self.map_redis_error(e, "find_by_status_paginated_filtered"))?;
            all_ids.extend(ids_with_scores);
        }

        drop(conn);

        // Dedup across statuses, keeping the extreme score for the sort direction.
        let mut id_map: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
        for (id, score) in all_ids {
            id_map
                .entry(id)
                .and_modify(|s| {
                    if oldest_first {
                        if score < *s {
                            *s = score
                        }
                    } else if score > *s {
                        *s = score
                    }
                })
                .or_insert(score);
        }

        let mut sorted_ids: Vec<(String, f64)> = id_map.into_iter().collect();
        if oldest_first {
            sorted_ids.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        } else {
            sorted_ids.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        }
        let ordered_ids: Vec<String> = sorted_ids.into_iter().map(|(id, _)| id).collect();

        // Load all matching transactions, then filter + paginate, preserving sort order.
        let fetched = self.get_transactions_by_ids(&ordered_ids).await?;
        let mut by_id: std::collections::HashMap<String, TransactionRepoModel> = fetched
            .results
            .into_iter()
            .map(|t| (t.id.clone(), t))
            .collect();

        let filtered: Vec<TransactionRepoModel> = ordered_ids
            .iter()
            .filter_map(|id| by_id.remove(id))
            .filter(|t| t.is_canceled != Some(true))
            .collect();

        let total = filtered.len() as u64;
        let start = ((query.page.saturating_sub(1)) * query.per_page) as usize;
        let items: Vec<TransactionRepoModel> = filtered
            .into_iter()
            .skip(start)
            .take(query.per_page as usize)
            .collect();

        Ok(PaginatedResult {
            items,
            total,
            page: query.page,
            per_page: query.per_page,
        })
    }

    async fn find_by_nonce(
        &self,
        relayer_id: &str,
        nonce: u64,
    ) -> Result<Option<TransactionRepoModel>, RepositoryError> {
        self.find_by_nonce_on(
            self.connections.reader(),
            relayer_id,
            nonce,
            "find_by_nonce",
        )
        .await
    }

    async fn find_by_nonce_on_primary(
        &self,
        relayer_id: &str,
        nonce: u64,
    ) -> Result<Option<TransactionRepoModel>, RepositoryError> {
        self.find_by_nonce_on(
            self.connections.primary(),
            relayer_id,
            nonce,
            "find_by_nonce_on_primary",
        )
        .await
    }

    async fn get_nonce_occupancy(
        &self,
        relayer_id: &str,
        from_nonce: u64,
        to_nonce: u64,
    ) -> Result<Vec<(u64, Option<TransactionStatus>)>, RepositoryError> {
        if from_nonce >= to_nonce {
            return Ok(vec![]);
        }

        let nonces: Vec<u64> = (from_nonce..to_nonce).collect();
        let nonce_keys: Vec<String> = nonces
            .iter()
            .map(|n| self.relayer_nonce_key(relayer_id, *n))
            .collect();

        // Phase 1: MGET nonce keys → tx_ids (single round trip)
        // Uses primary to avoid replica lag fabricating false gaps.
        let mut conn = self
            .get_connection(self.connections.primary(), "get_nonce_occupancy")
            .await?;
        let tx_ids: Vec<Option<String>> = redis::cmd("MGET")
            .arg(&nonce_keys)
            .query_async(&mut conn)
            .await
            .map_err(|e| self.map_redis_error(e, "get_nonce_occupancy:mget_nonces"))?;

        // Build tx data keys for non-None slots. We know the relayer_id so we
        // skip the reverse lookup and go straight to the data key.
        let mut tx_key_entries: Vec<(usize, String)> = Vec::new();
        for (i, tx_id) in tx_ids.iter().enumerate() {
            if let Some(id) = tx_id {
                tx_key_entries.push((i, self.tx_key(relayer_id, id)));
            }
        }

        // Phase 2: MGET tx data keys → JSON blobs (single round trip)
        let tx_statuses: Vec<Option<TransactionStatus>> = if tx_key_entries.is_empty() {
            vec![]
        } else {
            let data_keys: Vec<&str> = tx_key_entries.iter().map(|(_, k)| k.as_str()).collect();
            let raw_values: Vec<Option<String>> = redis::cmd("MGET")
                .arg(&data_keys)
                .query_async(&mut conn)
                .await
                .map_err(|e| self.map_redis_error(e, "get_nonce_occupancy:mget_txs"))?;

            raw_values
                .into_iter()
                .enumerate()
                .map(|(i, v)| {
                    v.and_then(|json| {
                        match serde_json::from_str::<TransactionRepoModel>(&json) {
                            Ok(tx) => Some(tx.status),
                            Err(e) => {
                                let nonce = tx_key_entries.get(i).map(|(idx, _)| nonces[*idx]);
                                warn!(
                                    relayer_id = %relayer_id,
                                    nonce = ?nonce,
                                    error = %e,
                                    "get_nonce_occupancy: failed to deserialize transaction, treating as empty"
                                );
                                None
                            }
                        }
                    })
                })
                .collect()
        };

        // Assemble results
        let mut results: Vec<(u64, Option<TransactionStatus>)> =
            nonces.iter().map(|n| (*n, None)).collect();

        for (idx, (original_idx, _)) in tx_key_entries.iter().enumerate() {
            if let Some(status) = tx_statuses.get(idx).and_then(|s| s.clone()) {
                results[*original_idx].1 = Some(status);
            }
        }

        Ok(results)
    }

    async fn update_status(
        &self,
        tx_id: String,
        status: TransactionStatus,
    ) -> Result<TransactionRepoModel, RepositoryError> {
        let update = TransactionUpdateRequest {
            status: Some(status),
            ..Default::default()
        };
        self.partial_update(tx_id, update).await
    }

    async fn partial_update(
        &self,
        tx_id: String,
        update: TransactionUpdateRequest,
    ) -> Result<TransactionRepoModel, RepositoryError> {
        self.apply_patch(tx_id, update, None).await
    }

    async fn partial_update_if_version(
        &self,
        tx_id: String,
        expected_version: u64,
        update: TransactionUpdateRequest,
    ) -> Result<TransactionRepoModel, RepositoryError> {
        self.apply_patch(tx_id, update, Some(expected_version))
            .await
    }

    async fn reconcile_stale_status_indexes(
        &self,
        relayer_id: &str,
    ) -> Result<usize, RepositoryError> {
        let cutoff_ms =
            (Utc::now() - chrono::Duration::seconds(STALE_INDEX_MIN_AGE_SECS)).timestamp_millis();
        let mut total_repaired = 0usize;
        let mut per_status_counts = Vec::new();

        // Non-final indexes: promote finalized ghosts into their final index so
        // the following cleanup run reaps them; purge entries whose body is gone.
        for status in NON_FINAL_STATUS_INDEXES {
            let repaired = self
                .reconcile_status_index(relayer_id, status, cutoff_ms, ReconcileMode::Promote)
                .await?;
            if repaired > 0 {
                per_status_counts.push((status.to_string(), repaired));
                total_repaired += repaired;
            }
        }

        // Final indexes: purge body-less orphans. These are dangles left when a
        // body was deleted (crash or partial delete) but its final-index entry
        // survived — nothing else ever reaps them.
        for status in FINAL_TRANSACTION_STATUSES {
            let repaired = self
                .reconcile_status_index(relayer_id, status, cutoff_ms, ReconcileMode::PurgeOrphans)
                .await?;
            if repaired > 0 {
                per_status_counts.push((status.to_string(), repaired));
                total_repaired += repaired;
            }
        }

        if total_repaired > 0 {
            info!(
                relayer_id = %relayer_id,
                repaired_count = total_repaired,
                per_status_counts = ?per_status_counts,
                "reconciled stale transaction status indexes"
            );
        }

        Ok(total_repaired)
    }

    async fn update_network_data(
        &self,
        tx_id: String,
        network_data: NetworkTransactionData,
    ) -> Result<TransactionRepoModel, RepositoryError> {
        let update = TransactionUpdateRequest {
            network_data: Some(network_data),
            ..Default::default()
        };
        self.partial_update(tx_id, update).await
    }

    async fn set_sent_at(
        &self,
        tx_id: String,
        sent_at: String,
    ) -> Result<TransactionRepoModel, RepositoryError> {
        let update = TransactionUpdateRequest {
            sent_at: Some(sent_at),
            ..Default::default()
        };
        self.partial_update(tx_id, update).await
    }

    async fn increment_status_check_failures(
        &self,
        tx_id: String,
    ) -> Result<TransactionRepoModel, RepositoryError> {
        self.run_atomic_script(
            r#"
            local function set_obj(json, key, tbl)
                local enc = cjson.encode(tbl)
                local r, n = string.gsub(json, '"'..key..'"%s*:%s*%b{}', '"'..key..'":'..enc, 1)
                if n > 0 then return r end
                r, n = string.gsub(json, '"'..key..'"%s*:%s*null', '"'..key..'":'..enc, 1)
                if n > 0 then return r end
                return string.gsub(json, '}%s*$', ',"'..key..'":'..enc..'}', 1)
            end

            local relayer_id = redis.call('GET', KEYS[1])
            if not relayer_id then return false end

            local tx_key = ARGV[1] .. relayer_id .. ARGV[2]
            local current = redis.call('GET', tx_key)
            if not current then return false end

            local tx = cjson.decode(current)
            local final_states = {confirmed=true, failed=true, expired=true, canceled=true}
            if final_states[tx["status"]] then return current end

            local metadata = tx["metadata"]
            if type(metadata) ~= 'table' then metadata = {} end
            metadata["consecutive_failures"] = (metadata["consecutive_failures"] or 0) + 1
            metadata["total_failures"] = (metadata["total_failures"] or 0) + 1

            local updated = set_obj(current, "metadata", metadata)
            redis.call('SET', tx_key, updated)
            return updated
            "#,
            &tx_id,
            &[],
            "increment_status_check_failures",
        )
        .await
    }

    async fn reset_status_check_consecutive_failures(
        &self,
        tx_id: String,
    ) -> Result<TransactionRepoModel, RepositoryError> {
        self.run_atomic_script(
            r#"
            local function set_obj(json, key, tbl)
                local enc = cjson.encode(tbl)
                local r, n = string.gsub(json, '"'..key..'"%s*:%s*%b{}', '"'..key..'":'..enc, 1)
                if n > 0 then return r end
                r, n = string.gsub(json, '"'..key..'"%s*:%s*null', '"'..key..'":'..enc, 1)
                if n > 0 then return r end
                return string.gsub(json, '}%s*$', ',"'..key..'":'..enc..'}', 1)
            end

            local relayer_id = redis.call('GET', KEYS[1])
            if not relayer_id then return false end

            local tx_key = ARGV[1] .. relayer_id .. ARGV[2]
            local current = redis.call('GET', tx_key)
            if not current then return false end

            local tx = cjson.decode(current)
            local final_states = {confirmed=true, failed=true, expired=true, canceled=true}
            if final_states[tx["status"]] then return current end

            local metadata = tx["metadata"]
            if type(metadata) ~= 'table' then metadata = {} end
            metadata["consecutive_failures"] = 0

            local updated = set_obj(current, "metadata", metadata)
            redis.call('SET', tx_key, updated)
            return updated
            "#,
            &tx_id,
            &[],
            "reset_status_check_consecutive_failures",
        )
        .await
    }

    async fn record_stellar_insufficient_fee_retry(
        &self,
        tx_id: String,
        sent_at: String,
    ) -> Result<TransactionRepoModel, RepositoryError> {
        self.run_atomic_script(
            r#"
            local function set_str(json, key, val)
                local enc = cjson.encode(val)
                local r, n = string.gsub(json, '"'..key..'"%s*:%s*"[^"]*"', '"'..key..'":'..enc, 1)
                if n > 0 then return r end
                r, n = string.gsub(json, '"'..key..'"%s*:%s*null', '"'..key..'":'..enc, 1)
                if n > 0 then return r end
                return string.gsub(json, '}%s*$', ',"'..key..'":'..enc..'}', 1)
            end
            local function set_obj(json, key, tbl)
                local enc = cjson.encode(tbl)
                local r, n = string.gsub(json, '"'..key..'"%s*:%s*%b{}', '"'..key..'":'..enc, 1)
                if n > 0 then return r end
                r, n = string.gsub(json, '"'..key..'"%s*:%s*null', '"'..key..'":'..enc, 1)
                if n > 0 then return r end
                return string.gsub(json, '}%s*$', ',"'..key..'":'..enc..'}', 1)
            end

            local relayer_id = redis.call('GET', KEYS[1])
            if not relayer_id then return false end

            local tx_key = ARGV[1] .. relayer_id .. ARGV[2]
            local current = redis.call('GET', tx_key)
            if not current then return false end

            local tx = cjson.decode(current)
            local final_states = {confirmed=true, failed=true, expired=true, canceled=true}
            if final_states[tx["status"]] then return current end

            local metadata = tx["metadata"]
            if type(metadata) ~= 'table' then metadata = {} end
            metadata["insufficient_fee_retries"] = (metadata["insufficient_fee_retries"] or 0) + 1

            local updated = set_str(current, "sent_at", ARGV[3])
            updated = set_obj(updated, "metadata", metadata)
            redis.call('SET', tx_key, updated)
            return updated
            "#,
            &tx_id,
            &[&sent_at],
            "record_stellar_insufficient_fee_retry",
        )
        .await
    }

    async fn record_stellar_try_again_later_retry(
        &self,
        tx_id: String,
        sent_at: String,
    ) -> Result<TransactionRepoModel, RepositoryError> {
        self.run_atomic_script(
            r#"
            local function set_str(json, key, val)
                local enc = cjson.encode(val)
                local r, n = string.gsub(json, '"'..key..'"%s*:%s*"[^"]*"', '"'..key..'":'..enc, 1)
                if n > 0 then return r end
                r, n = string.gsub(json, '"'..key..'"%s*:%s*null', '"'..key..'":'..enc, 1)
                if n > 0 then return r end
                return string.gsub(json, '}%s*$', ',"'..key..'":'..enc..'}', 1)
            end
            local function set_obj(json, key, tbl)
                local enc = cjson.encode(tbl)
                local r, n = string.gsub(json, '"'..key..'"%s*:%s*%b{}', '"'..key..'":'..enc, 1)
                if n > 0 then return r end
                r, n = string.gsub(json, '"'..key..'"%s*:%s*null', '"'..key..'":'..enc, 1)
                if n > 0 then return r end
                return string.gsub(json, '}%s*$', ',"'..key..'":'..enc..'}', 1)
            end

            local relayer_id = redis.call('GET', KEYS[1])
            if not relayer_id then return false end

            local tx_key = ARGV[1] .. relayer_id .. ARGV[2]
            local current = redis.call('GET', tx_key)
            if not current then return false end

            local tx = cjson.decode(current)
            local final_states = {confirmed=true, failed=true, expired=true, canceled=true}
            if final_states[tx["status"]] then return current end

            local metadata = tx["metadata"]
            if type(metadata) ~= 'table' then metadata = {} end
            metadata["try_again_later_retries"] = (metadata["try_again_later_retries"] or 0) + 1

            local updated = set_str(current, "sent_at", ARGV[3])
            updated = set_obj(updated, "metadata", metadata)
            redis.call('SET', tx_key, updated)
            return updated
            "#,
            &tx_id,
            &[&sent_at],
            "record_stellar_try_again_later_retry",
        )
        .await
    }

    async fn set_confirmed_at(
        &self,
        tx_id: String,
        confirmed_at: String,
    ) -> Result<TransactionRepoModel, RepositoryError> {
        let update = TransactionUpdateRequest {
            confirmed_at: Some(confirmed_at),
            ..Default::default()
        };
        self.partial_update(tx_id, update).await
    }

    /// Count transactions by status using Redis ZCARD (O(1) per sorted set).
    /// Much more efficient than find_by_status when you only need the count.
    /// Triggers migration from legacy SETs if needed.
    async fn count_by_status(
        &self,
        relayer_id: &str,
        statuses: &[TransactionStatus],
    ) -> Result<u64, RepositoryError> {
        // Migrate first: ensure_status_sorted_set takes its own connection, so it must not run
        // while this method holds one.
        for status in statuses {
            self.ensure_status_sorted_set(relayer_id, status).await?;
        }

        let mut conn = self
            .get_connection(self.connections.reader(), "count_by_status")
            .await?;
        let mut total_count: u64 = 0;

        for status in statuses {
            let sorted_key = self.relayer_status_sorted_key(relayer_id, status);
            let count: u64 = conn
                .zcard(&sorted_key)
                .await
                .map_err(|e| self.map_redis_error(e, "count_by_status"))?;
            total_count += count;
        }

        debug!(relayer_id = %relayer_id, count = %total_count, "counted transactions by status");
        Ok(total_count)
    }

    async fn delete_by_ids(&self, ids: Vec<String>) -> Result<BatchDeleteResult, RepositoryError> {
        if ids.is_empty() {
            debug!("no transaction IDs provided for batch delete");
            return Ok(BatchDeleteResult::default());
        }

        debug!(count = %ids.len(), "batch deleting transactions by IDs (with fetch)");

        // Fetch transactions to get their data for index cleanup
        let batch_result = self.get_transactions_by_ids(&ids).await?;

        // Convert to delete requests
        let requests: Vec<TransactionDeleteRequest> = batch_result
            .results
            .iter()
            .map(|tx| TransactionDeleteRequest {
                id: tx.id.clone(),
                relayer_id: tx.relayer_id.clone(),
                nonce: self.extract_nonce(&tx.network_data),
            })
            .collect();

        // Track IDs that weren't found
        let mut result = self.delete_by_requests(requests).await?;

        // Add the IDs that weren't found during fetch
        for id in batch_result.failed_ids {
            result
                .failed
                .push((id.clone(), format!("Transaction with ID {id} not found")));
        }

        Ok(result)
    }

    async fn delete_by_requests(
        &self,
        requests: Vec<TransactionDeleteRequest>,
    ) -> Result<BatchDeleteResult, RepositoryError> {
        if requests.is_empty() {
            debug!("no delete requests provided for batch delete");
            return Ok(BatchDeleteResult::default());
        }

        debug!(count = %requests.len(), "batch deleting transactions by requests (no fetch)");
        let mut conn = self
            .get_connection(self.connections.primary(), "batch_delete_no_fetch")
            .await?;
        let mut pipe = redis::pipe();
        pipe.atomic();

        // All possible statuses for index cleanup
        let all_statuses = [
            TransactionStatus::Canceled,
            TransactionStatus::Pending,
            TransactionStatus::Sent,
            TransactionStatus::Submitted,
            TransactionStatus::Mined,
            TransactionStatus::Confirmed,
            TransactionStatus::Failed,
            TransactionStatus::Expired,
        ];

        // Build pipeline for all deletions and index removals
        for req in &requests {
            // Delete transaction data
            let tx_key = self.tx_key(&req.relayer_id, &req.id);
            pipe.del(&tx_key);

            // Delete reverse lookup
            let reverse_key = self.tx_to_relayer_key(&req.id);
            pipe.del(&reverse_key);

            // Remove from all possible status indexes
            for status in &all_statuses {
                let status_sorted_key = self.relayer_status_sorted_key(&req.relayer_id, status);
                pipe.zrem(&status_sorted_key, &req.id);

                let status_legacy_key = self.relayer_status_key(&req.relayer_id, status);
                pipe.srem(&status_legacy_key, &req.id);
            }

            // Remove nonce index if exists
            if let Some(nonce) = req.nonce {
                let nonce_key = self.relayer_nonce_key(&req.relayer_id, nonce);
                pipe.del(&nonce_key);
            }

            // Remove from per-relayer sorted set by created_at
            let relayer_sorted_key = self.relayer_tx_by_created_at_key(&req.relayer_id);
            pipe.zrem(&relayer_sorted_key, &req.id);
        }

        // Execute the entire pipeline in one round-trip
        match pipe.exec_async(&mut conn).await {
            Ok(_) => {
                let deleted_count = requests.len();
                debug!(
                    deleted_count = %deleted_count,
                    "batch delete completed"
                );
                Ok(BatchDeleteResult {
                    deleted_count,
                    failed: vec![],
                })
            }
            Err(e) => {
                error!(error = %e, "batch delete pipeline failed");
                // Mark all requests as failed
                let failed: Vec<(String, String)> = requests
                    .iter()
                    .map(|req| (req.id.clone(), format!("Redis pipeline error: {e}")))
                    .collect();
                Ok(BatchDeleteResult {
                    deleted_count: 0,
                    failed,
                })
            }
        }
    }

    async fn reserve_idempotency_key(
        &self,
        relayer_id: &str,
        key: &str,
        record: &IdempotencyRecord,
        ttl_seconds: u64,
    ) -> Result<bool, RepositoryError> {
        let value = serde_json::to_string(record).map_err(|e| {
            RepositoryError::InvalidData(format!("Failed to serialize idempotency record: {e}"))
        })?;

        let redis_key = self.relayer_idempotency_key(relayer_id, key);
        let mut conn = self
            .get_connection(self.connections.primary(), "reserve_idempotency_key")
            .await?;

        // Single atomic check-and-set: only set the key if it does not exist.
        let result: Option<String> = redis::cmd("SET")
            .arg(&redis_key)
            .arg(&value)
            .arg("NX")
            .arg("EX")
            .arg(ttl_seconds)
            .query_async(&mut conn)
            .await
            .map_err(|e| self.map_redis_error(e, "reserve_idempotency_key"))?;

        Ok(result.is_some())
    }

    async fn get_idempotency_record(
        &self,
        relayer_id: &str,
        key: &str,
    ) -> Result<Option<IdempotencyRecord>, RepositoryError> {
        let redis_key = self.relayer_idempotency_key(relayer_id, key);
        let mut conn = self
            .get_connection(self.connections.primary(), "get_idempotency_record")
            .await?;

        let value: Option<String> = conn
            .get(&redis_key)
            .await
            .map_err(|e| self.map_redis_error(e, "get_idempotency_record"))?;

        match value {
            Some(json) => Ok(Some(self.deserialize_entity::<IdempotencyRecord>(
                &json,
                &redis_key,
                "IdempotencyRecord",
            )?)),
            None => Ok(None),
        }
    }

    async fn release_idempotency_key_if_unused(
        &self,
        relayer_id: &str,
        key: &str,
        tx_id: &str,
    ) -> Result<bool, RepositoryError> {
        let redis_key = self.relayer_idempotency_key(relayer_id, key);
        let reverse_key = self.tx_to_relayer_key(tx_id);
        let mut conn = self
            .get_connection(
                self.connections.primary(),
                "release_idempotency_key_if_unused",
            )
            .await?;

        // Atomic on the primary: delete the key only when it still holds this
        // request's reservation and the transaction was never stored. `create`
        // writes the reverse lookup key with the record.
        let script = Script::new(
            r#"
            local current = redis.call('GET', KEYS[1])
            if not current then return 0 end
            if cjson.decode(current).tx_id ~= ARGV[1] then return 0 end
            if redis.call('EXISTS', KEYS[2]) == 1 then return 0 end
            return redis.call('DEL', KEYS[1])
            "#,
        );
        let deleted: i64 = script
            .key(&redis_key)
            .key(&reverse_key)
            .arg(tx_id)
            .invoke_async(&mut conn)
            .await
            .map_err(|e| self.map_redis_error(e, "release_idempotency_key_if_unused"))?;

        Ok(deleted == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{
        evm::Speed, EvmTransactionData, MemoSpec, NetworkType, StellarTransactionData,
        TransactionInput,
    };
    use alloy::primitives::U256;
    use deadpool_redis::{Config, Runtime};
    use lazy_static::lazy_static;
    use std::str::FromStr;
    use tokio;
    use uuid::Uuid;

    use tokio::sync::Mutex;

    // Use a mutex to ensure tests don't run in parallel when modifying env vars
    lazy_static! {
        static ref ENV_MUTEX: Mutex<()> = Mutex::new(());
    }

    // Helper function to create test transactions
    fn create_test_transaction(id: &str) -> TransactionRepoModel {
        TransactionRepoModel {
            version: 0,
            id: id.to_string(),
            relayer_id: "relayer-1".to_string(),
            status: TransactionStatus::Pending,
            status_reason: None,
            created_at: "2025-01-27T15:31:10.777083+00:00".to_string(),
            sent_at: Some("2025-01-27T15:31:10.777083+00:00".to_string()),
            confirmed_at: Some("2025-01-27T15:31:10.777083+00:00".to_string()),
            valid_until: None,
            delete_at: None,
            network_type: NetworkType::Evm,
            priced_at: None,
            hashes: vec![],
            network_data: NetworkTransactionData::Evm(EvmTransactionData {
                gas_price: Some(1000000000),
                gas_limit: Some(21000),
                nonce: Some(1),
                value: U256::from_str("1000000000000000000").unwrap(),
                data: Some("0x".to_string()),
                from: "0xSender".to_string(),
                to: Some("0xRecipient".to_string()),
                chain_id: 1,
                signature: None,
                hash: Some(format!("0x{id}")),
                speed: Some(Speed::Fast),
                max_fee_per_gas: None,
                max_priority_fee_per_gas: None,
                raw: None,
            }),
            noop_count: None,
            is_canceled: Some(false),
            metadata: None,
        }
    }

    fn create_test_transaction_with_relayer(id: &str, relayer_id: &str) -> TransactionRepoModel {
        let mut tx = create_test_transaction(id);
        tx.relayer_id = relayer_id.to_string();
        tx
    }

    fn create_stellar_test_transaction(
        id: &str,
        relayer_id: &str,
        sequence_number: i64,
        max_fee: i64,
        memo_id: u64,
    ) -> TransactionRepoModel {
        let mut tx = create_test_transaction_with_relayer(id, relayer_id);
        tx.network_type = NetworkType::Stellar;
        tx.network_data = NetworkTransactionData::Stellar(StellarTransactionData {
            source_account: "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF".to_string(),
            fee: Some(100),
            sequence_number: Some(sequence_number),
            memo: Some(MemoSpec::Id { value: memo_id }),
            valid_until: None,
            network_passphrase: "Test SDF Network ; September 2015".to_string(),
            signatures: vec![],
            hash: None,
            simulation_transaction_data: None,
            transaction_input: TransactionInput::SignedXdr {
                xdr: "AAAA".to_string(),
                max_fee,
            },
            signed_envelope_xdr: None,
            transaction_result_xdr: None,
        });
        tx
    }

    fn create_test_transaction_with_status(
        id: &str,
        relayer_id: &str,
        status: TransactionStatus,
    ) -> TransactionRepoModel {
        let mut tx = create_test_transaction_with_relayer(id, relayer_id);
        tx.status = status;
        tx
    }

    fn create_test_transaction_with_nonce(
        id: &str,
        nonce: u64,
        relayer_id: &str,
    ) -> TransactionRepoModel {
        let mut tx = create_test_transaction_with_relayer(id, relayer_id);
        if let NetworkTransactionData::Evm(ref mut evm_data) = tx.network_data {
            evm_data.nonce = Some(nonce);
        }
        tx
    }

    async fn setup_test_repo() -> RedisTransactionRepository {
        setup_test_repo_with_pool_size(16).await
    }

    async fn setup_test_repo_with_pool_size(pool_size: usize) -> RedisTransactionRepository {
        let redis_url = crate::repositories::redis_test_url();

        let cfg = Config::from_url(&redis_url);
        let pool = Arc::new(
            cfg.builder()
                .expect("Failed to create pool builder")
                .max_size(pool_size)
                .runtime(Runtime::Tokio1)
                .build()
                .expect("Failed to build Redis pool"),
        );

        // Create RedisConnections with same pool for both primary and reader (for testing)
        let connections = Arc::new(RedisConnections::new_single_pool(pool));

        let random_id = Uuid::new_v4().to_string();
        let key_prefix = format!("test_prefix:{random_id}");

        RedisTransactionRepository::new(connections, key_prefix)
            .expect("Failed to create RedisTransactionRepository")
    }

    fn old_status_score() -> f64 {
        (Utc::now() - chrono::Duration::hours(2)).timestamp_millis() as f64
    }

    async fn zadd_status_member(
        repo: &RedisTransactionRepository,
        relayer_id: &str,
        status: &TransactionStatus,
        tx_id: &str,
        score: f64,
    ) {
        let key = repo.relayer_status_sorted_key(relayer_id, status);
        let mut conn = repo
            .get_connection(repo.connections.primary(), "test_zadd_status_member")
            .await
            .unwrap();
        redis::cmd("ZADD")
            .arg(&key)
            .arg(score)
            .arg(tx_id)
            .query_async::<()>(&mut conn)
            .await
            .unwrap();
    }

    async fn zrem_status_member(
        repo: &RedisTransactionRepository,
        relayer_id: &str,
        status: &TransactionStatus,
        tx_id: &str,
    ) {
        let key = repo.relayer_status_sorted_key(relayer_id, status);
        let mut conn = repo
            .get_connection(repo.connections.primary(), "test_zrem_status_member")
            .await
            .unwrap();
        redis::cmd("ZREM")
            .arg(&key)
            .arg(tx_id)
            .query_async::<()>(&mut conn)
            .await
            .unwrap();
    }

    async fn status_member_exists(
        repo: &RedisTransactionRepository,
        relayer_id: &str,
        status: &TransactionStatus,
        tx_id: &str,
    ) -> bool {
        let key = repo.relayer_status_sorted_key(relayer_id, status);
        let mut conn = repo
            .get_connection(repo.connections.primary(), "test_status_member_exists")
            .await
            .unwrap();
        let score: Option<f64> = redis::cmd("ZSCORE")
            .arg(&key)
            .arg(tx_id)
            .query_async(&mut conn)
            .await
            .unwrap();
        score.is_some()
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_methods_work_with_single_connection_pool() {
        let repo = setup_test_repo_with_pool_size(1).await;
        let relayer_id = Uuid::new_v4().to_string();
        let id = Uuid::new_v4().to_string();
        let other_id = Uuid::new_v4().to_string();
        let pending = [TransactionStatus::Pending];
        let query = || PaginationQuery {
            page: 1,
            per_page: 10,
        };

        let tx = create_test_transaction_with_nonce(&id, 7, &relayer_id);
        single_conn!("create", repo.create(tx.clone())).unwrap();
        single_conn!(
            "create (second)",
            repo.create(create_test_transaction_with_nonce(
                &other_id,
                8,
                &relayer_id
            ))
        )
        .unwrap();

        single_conn!("get_by_id", repo.get_by_id(id.clone())).unwrap();
        single_conn!("list_all", repo.list_all()).unwrap();
        single_conn!("list_paginated", repo.list_paginated(query())).unwrap();
        single_conn!("count", repo.count()).unwrap();
        single_conn!("has_entries", repo.has_entries()).unwrap();
        single_conn!(
            "find_by_relayer_id",
            repo.find_by_relayer_id(&relayer_id, query())
        )
        .unwrap();
        single_conn!("find_by_status", repo.find_by_status(&relayer_id, &pending)).unwrap();
        single_conn!(
            "find_by_status_paginated",
            repo.find_by_status_paginated(&relayer_id, &pending, query(), true)
        )
        .unwrap();
        single_conn!(
            "find_by_status_paginated_filtered",
            repo.find_by_status_paginated_filtered(&relayer_id, &pending, query(), false, true)
        )
        .unwrap();
        single_conn!(
            "count_by_status",
            repo.count_by_status(&relayer_id, &pending)
        )
        .unwrap();
        single_conn!("find_by_nonce", repo.find_by_nonce(&relayer_id, 7)).unwrap();
        single_conn!(
            "get_nonce_occupancy",
            repo.get_nonce_occupancy(&relayer_id, 6, 9)
        )
        .unwrap();

        single_conn!("update", repo.update(id.clone(), tx.clone())).unwrap();
        single_conn!(
            "update_status",
            repo.update_status(id.clone(), TransactionStatus::Sent)
        )
        .unwrap();
        single_conn!(
            "partial_update",
            repo.partial_update(
                id.clone(),
                TransactionUpdateRequest {
                    status: Some(TransactionStatus::Submitted),
                    ..Default::default()
                }
            )
        )
        .unwrap();
        single_conn!(
            "update_network_data",
            repo.update_network_data(id.clone(), tx.network_data.clone())
        )
        .unwrap();
        single_conn!(
            "set_sent_at",
            repo.set_sent_at(id.clone(), Utc::now().to_rfc3339())
        )
        .unwrap();
        single_conn!(
            "set_confirmed_at",
            repo.set_confirmed_at(id.clone(), Utc::now().to_rfc3339())
        )
        .unwrap();
        single_conn!(
            "increment_status_check_failures",
            repo.increment_status_check_failures(id.clone())
        )
        .unwrap();
        single_conn!(
            "reset_status_check_consecutive_failures",
            repo.reset_status_check_consecutive_failures(id.clone())
        )
        .unwrap();
        single_conn!(
            "reconcile_stale_status_indexes",
            repo.reconcile_stale_status_indexes(&relayer_id)
        )
        .unwrap();

        single_conn!(
            "get_by_id_on_primary",
            repo.get_by_id_on_primary(id.clone())
        )
        .unwrap();
        single_conn!(
            "find_by_nonce_on_primary",
            repo.find_by_nonce_on_primary(&relayer_id, 7)
        )
        .unwrap();
        let version = single_conn!("get_by_id (version)", repo.get_by_id(id.clone()))
            .unwrap()
            .version;
        single_conn!(
            "partial_update_if_version",
            repo.partial_update_if_version(
                id.clone(),
                version,
                TransactionUpdateRequest {
                    status_reason: Some("checked".to_string()),
                    ..Default::default()
                }
            )
        )
        .unwrap();

        let idempotency_key = Uuid::new_v4().to_string();
        let record = test_idempotency_record("fingerprint", &id);
        single_conn!(
            "reserve_idempotency_key",
            repo.reserve_idempotency_key(&relayer_id, &idempotency_key, &record, 60)
        )
        .unwrap();
        single_conn!(
            "get_idempotency_record",
            repo.get_idempotency_record(&relayer_id, &idempotency_key)
        )
        .unwrap();
        single_conn!(
            "release_idempotency_key_if_unused",
            repo.release_idempotency_key_if_unused(&relayer_id, &idempotency_key, &id)
        )
        .unwrap();

        single_conn!("delete_by_id", repo.delete_by_id(id.clone())).unwrap();
        single_conn!("delete_by_ids", repo.delete_by_ids(vec![other_id.clone()])).unwrap();
        assert_eq!(single_conn!("count (after)", repo.count()).unwrap(), 0);
        single_conn!("drop_all_entries", repo.drop_all_entries()).unwrap();
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_new_repository_creation() {
        let repo = setup_test_repo().await;
        assert!(repo.key_prefix.contains("test_prefix"));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_new_repository_empty_prefix_fails() {
        let redis_url = crate::repositories::redis_test_url();
        let cfg = Config::from_url(&redis_url);
        let pool = Arc::new(
            cfg.builder()
                .expect("Failed to create pool builder")
                .max_size(16)
                .runtime(Runtime::Tokio1)
                .build()
                .expect("Failed to build Redis pool"),
        );
        let connections = Arc::new(RedisConnections::new_single_pool(pool));

        let result = RedisTransactionRepository::new(connections, "".to_string());
        assert!(matches!(result, Err(RepositoryError::InvalidData(_))));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_key_generation() {
        let repo = setup_test_repo().await;

        assert!(repo
            .tx_key("relayer-1", "test-id")
            .contains(":relayer:relayer-1:tx:test-id"));
        assert!(repo
            .tx_to_relayer_key("test-id")
            .contains(":relayer:tx_to_relayer:test-id"));
        assert!(repo.relayer_list_key().contains(":relayer_list"));
        assert!(repo
            .relayer_status_key("relayer-1", &TransactionStatus::Pending)
            .contains(":relayer:relayer-1:status:Pending"));
        assert!(repo
            .relayer_nonce_key("relayer-1", 42)
            .contains(":relayer:relayer-1:nonce:42"));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_serialize_deserialize_transaction() {
        let repo = setup_test_repo().await;
        let tx = create_test_transaction("test-1");

        let serialized = repo
            .serialize_entity(&tx, |t| &t.id, "transaction")
            .expect("Serialization should succeed");
        let deserialized: TransactionRepoModel = repo
            .deserialize_entity(&serialized, "test-1", "transaction")
            .expect("Deserialization should succeed");

        assert_eq!(tx.id, deserialized.id);
        assert_eq!(tx.relayer_id, deserialized.relayer_id);
        assert_eq!(tx.status, deserialized.status);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_extract_nonce() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let relayer_id = Uuid::new_v4().to_string();
        let tx_with_nonce = create_test_transaction_with_nonce(&random_id, 42, &relayer_id);

        let nonce = repo.extract_nonce(&tx_with_nonce.network_data);
        assert_eq!(nonce, Some(42));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_create_transaction() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let tx = create_test_transaction(&random_id);

        let result = repo.create(tx.clone()).await.unwrap();
        assert_eq!(result.id, tx.id);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_get_transaction() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let tx = create_test_transaction(&random_id);

        repo.create(tx.clone()).await.unwrap();
        let stored = repo.get_by_id(random_id.to_string()).await.unwrap();
        assert_eq!(stored.id, tx.id);
        assert_eq!(stored.relayer_id, tx.relayer_id);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_update_transaction() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let mut tx = create_test_transaction(&random_id);

        repo.create(tx.clone()).await.unwrap();
        tx.status = TransactionStatus::Confirmed;

        let updated = repo.update(random_id.to_string(), tx).await.unwrap();
        assert!(matches!(updated.status, TransactionStatus::Confirmed));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_delete_transaction() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let tx = create_test_transaction(&random_id);

        repo.create(tx).await.unwrap();
        repo.delete_by_id(random_id.to_string()).await.unwrap();

        let result = repo.get_by_id(random_id.to_string()).await;
        assert!(matches!(result, Err(RepositoryError::NotFound(_))));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_list_all_transactions() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let random_id2 = Uuid::new_v4().to_string();

        let tx1 = create_test_transaction(&random_id);
        let tx2 = create_test_transaction(&random_id2);

        repo.create(tx1).await.unwrap();
        repo.create(tx2).await.unwrap();

        let transactions = repo.list_all().await.unwrap();
        assert!(transactions.len() >= 2);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_count_transactions() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let tx = create_test_transaction(&random_id);

        let count = repo.count().await.unwrap();
        repo.create(tx).await.unwrap();
        assert!(repo.count().await.unwrap() > count);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_get_nonexistent_transaction() {
        let repo = setup_test_repo().await;
        let result = repo.get_by_id("nonexistent".to_string()).await;
        assert!(matches!(result, Err(RepositoryError::NotFound(_))));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_duplicate_transaction_creation() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();

        let tx = create_test_transaction(&random_id);

        repo.create(tx.clone()).await.unwrap();
        let result = repo.create(tx).await;

        assert!(matches!(
            result,
            Err(RepositoryError::ConstraintViolation(_))
        ));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_update_nonexistent_transaction() {
        let repo = setup_test_repo().await;
        let tx = create_test_transaction("test-1");

        let result = repo.update("nonexistent".to_string(), tx).await;
        assert!(matches!(result, Err(RepositoryError::NotFound(_))));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_list_paginated() {
        let repo = setup_test_repo().await;

        // Create multiple transactions
        for _ in 1..=10 {
            let random_id = Uuid::new_v4().to_string();
            let tx = create_test_transaction(&random_id);
            repo.create(tx).await.unwrap();
        }

        // Test first page with 3 items per page
        let query = PaginationQuery {
            page: 1,
            per_page: 3,
        };
        let result = repo.list_paginated(query).await.unwrap();
        assert_eq!(result.items.len(), 3);
        assert!(result.total >= 10);
        assert_eq!(result.page, 1);
        assert_eq!(result.per_page, 3);

        // Test empty page (beyond total items)
        let query = PaginationQuery {
            page: 1000,
            per_page: 3,
        };
        let result = repo.list_paginated(query).await.unwrap();
        assert_eq!(result.items.len(), 0);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_find_by_relayer_id() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let random_id2 = Uuid::new_v4().to_string();
        let random_id3 = Uuid::new_v4().to_string();

        let tx1 = create_test_transaction_with_relayer(&random_id, "relayer-1");
        let tx2 = create_test_transaction_with_relayer(&random_id2, "relayer-1");
        let tx3 = create_test_transaction_with_relayer(&random_id3, "relayer-2");

        repo.create(tx1).await.unwrap();
        repo.create(tx2).await.unwrap();
        repo.create(tx3).await.unwrap();

        // Test finding transactions for relayer-1
        let query = PaginationQuery {
            page: 1,
            per_page: 10,
        };
        let result = repo
            .find_by_relayer_id("relayer-1", query.clone())
            .await
            .unwrap();
        assert!(result.total >= 2);
        assert!(result.items.len() >= 2);
        assert!(result.items.iter().all(|tx| tx.relayer_id == "relayer-1"));

        // Test finding transactions for relayer-2
        let result = repo
            .find_by_relayer_id("relayer-2", query.clone())
            .await
            .unwrap();
        assert!(result.total >= 1);
        assert!(!result.items.is_empty());
        assert!(result.items.iter().all(|tx| tx.relayer_id == "relayer-2"));

        // Test finding transactions for non-existent relayer
        let result = repo
            .find_by_relayer_id("non-existent", query.clone())
            .await
            .unwrap();
        assert_eq!(result.total, 0);
        assert_eq!(result.items.len(), 0);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_find_by_relayer_id_sorted_by_created_at_newest_first() {
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();

        // Create transactions with different created_at timestamps
        let mut tx1 = create_test_transaction_with_relayer("test-1", &relayer_id);
        tx1.created_at = "2025-01-27T10:00:00.000000+00:00".to_string(); // Oldest

        let mut tx2 = create_test_transaction_with_relayer("test-2", &relayer_id);
        tx2.created_at = "2025-01-27T12:00:00.000000+00:00".to_string(); // Middle

        let mut tx3 = create_test_transaction_with_relayer("test-3", &relayer_id);
        tx3.created_at = "2025-01-27T14:00:00.000000+00:00".to_string(); // Newest

        // Create transactions in non-chronological order to ensure sorting works
        repo.create(tx2.clone()).await.unwrap(); // Middle first
        repo.create(tx1.clone()).await.unwrap(); // Oldest second
        repo.create(tx3.clone()).await.unwrap(); // Newest last

        let query = PaginationQuery {
            page: 1,
            per_page: 10,
        };
        let result = repo.find_by_relayer_id(&relayer_id, query).await.unwrap();

        assert_eq!(result.total, 3);
        assert_eq!(result.items.len(), 3);

        // Verify transactions are sorted by created_at descending (newest first)
        assert_eq!(
            result.items[0].id, "test-3",
            "First item should be newest (test-3)"
        );
        assert_eq!(
            result.items[0].created_at,
            "2025-01-27T14:00:00.000000+00:00"
        );

        assert_eq!(
            result.items[1].id, "test-2",
            "Second item should be middle (test-2)"
        );
        assert_eq!(
            result.items[1].created_at,
            "2025-01-27T12:00:00.000000+00:00"
        );

        assert_eq!(
            result.items[2].id, "test-1",
            "Third item should be oldest (test-1)"
        );
        assert_eq!(
            result.items[2].created_at,
            "2025-01-27T10:00:00.000000+00:00"
        );
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_find_by_status() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let random_id2 = Uuid::new_v4().to_string();
        let random_id3 = Uuid::new_v4().to_string();
        let relayer_id = Uuid::new_v4().to_string();
        let tx1 = create_test_transaction_with_status(
            &random_id,
            &relayer_id,
            TransactionStatus::Pending,
        );
        let tx2 =
            create_test_transaction_with_status(&random_id2, &relayer_id, TransactionStatus::Sent);
        let tx3 = create_test_transaction_with_status(
            &random_id3,
            &relayer_id,
            TransactionStatus::Confirmed,
        );

        repo.create(tx1).await.unwrap();
        repo.create(tx2).await.unwrap();
        repo.create(tx3).await.unwrap();

        // Test finding pending transactions
        let result = repo
            .find_by_status(&relayer_id, &[TransactionStatus::Pending])
            .await
            .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].status, TransactionStatus::Pending);

        // Test finding multiple statuses
        let result = repo
            .find_by_status(
                &relayer_id,
                &[TransactionStatus::Pending, TransactionStatus::Sent],
            )
            .await
            .unwrap();
        assert_eq!(result.len(), 2);

        // Test finding non-existent status
        let result = repo
            .find_by_status(&relayer_id, &[TransactionStatus::Failed])
            .await
            .unwrap();
        assert_eq!(result.len(), 0);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_find_by_status_paginated() {
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();

        // Create 5 pending transactions with different timestamps
        for i in 1..=5 {
            let tx_id = Uuid::new_v4().to_string();
            let mut tx = create_test_transaction_with_status(
                &tx_id,
                &relayer_id,
                TransactionStatus::Pending,
            );
            tx.created_at = format!("2025-01-27T{:02}:00:00.000000+00:00", 10 + i);
            repo.create(tx).await.unwrap();
        }

        // Create 2 confirmed transactions
        for i in 6..=7 {
            let tx_id = Uuid::new_v4().to_string();
            let mut tx = create_test_transaction_with_status(
                &tx_id,
                &relayer_id,
                TransactionStatus::Confirmed,
            );
            tx.created_at = format!("2025-01-27T{:02}:00:00.000000+00:00", 10 + i);
            repo.create(tx).await.unwrap();
        }

        // Test first page (2 items per page)
        let query = PaginationQuery {
            page: 1,
            per_page: 2,
        };
        let result = repo
            .find_by_status_paginated(&relayer_id, &[TransactionStatus::Pending], query, false)
            .await
            .unwrap();

        assert_eq!(result.total, 5);
        assert_eq!(result.items.len(), 2);
        assert_eq!(result.page, 1);
        assert_eq!(result.per_page, 2);

        // Test second page
        let query = PaginationQuery {
            page: 2,
            per_page: 2,
        };
        let result = repo
            .find_by_status_paginated(&relayer_id, &[TransactionStatus::Pending], query, false)
            .await
            .unwrap();

        assert_eq!(result.total, 5);
        assert_eq!(result.items.len(), 2);
        assert_eq!(result.page, 2);

        // Test last page (partial)
        let query = PaginationQuery {
            page: 3,
            per_page: 2,
        };
        let result = repo
            .find_by_status_paginated(&relayer_id, &[TransactionStatus::Pending], query, false)
            .await
            .unwrap();

        assert_eq!(result.total, 5);
        assert_eq!(result.items.len(), 1);

        // Test multiple statuses
        let query = PaginationQuery {
            page: 1,
            per_page: 10,
        };
        let result = repo
            .find_by_status_paginated(
                &relayer_id,
                &[TransactionStatus::Pending, TransactionStatus::Confirmed],
                query,
                false,
            )
            .await
            .unwrap();

        assert_eq!(result.total, 7);
        assert_eq!(result.items.len(), 7);

        // Test empty result
        let query = PaginationQuery {
            page: 1,
            per_page: 10,
        };
        let result = repo
            .find_by_status_paginated(&relayer_id, &[TransactionStatus::Failed], query, false)
            .await
            .unwrap();

        assert_eq!(result.total, 0);
        assert_eq!(result.items.len(), 0);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_find_by_status_paginated_oldest_first() {
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();

        // Create 5 pending transactions with ascending timestamps
        for i in 1..=5 {
            let tx_id = format!("tx{}-{}", i, Uuid::new_v4());
            let mut tx = create_test_transaction(&tx_id);
            tx.relayer_id = relayer_id.clone();
            tx.status = TransactionStatus::Pending;
            tx.created_at = format!("2025-01-27T{:02}:00:00.000000+00:00", 10 + i);
            repo.create(tx).await.unwrap();
        }

        // Test oldest_first: true - should return oldest transactions first
        let query = PaginationQuery {
            page: 1,
            per_page: 3,
        };
        let result = repo
            .find_by_status_paginated(
                &relayer_id,
                &[TransactionStatus::Pending],
                query.clone(),
                true,
            )
            .await
            .unwrap();

        assert_eq!(result.total, 5);
        assert_eq!(result.items.len(), 3);
        // Verify ordering: oldest first (11:00, 12:00, 13:00)
        assert!(
            result.items[0].created_at < result.items[1].created_at,
            "First item should be older than second"
        );
        assert!(
            result.items[1].created_at < result.items[2].created_at,
            "Second item should be older than third"
        );

        // Contrast with oldest_first: false - should return newest first
        let result_newest = repo
            .find_by_status_paginated(&relayer_id, &[TransactionStatus::Pending], query, false)
            .await
            .unwrap();

        assert_eq!(result_newest.items.len(), 3);
        // Verify ordering: newest first (15:00, 14:00, 13:00)
        assert!(
            result_newest.items[0].created_at > result_newest.items[1].created_at,
            "First item should be newer than second"
        );
        assert!(
            result_newest.items[1].created_at > result_newest.items[2].created_at,
            "Second item should be newer than third"
        );
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_find_by_status_paginated_oldest_first_single_item() {
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();

        // Create transactions with specific timestamps
        let timestamps = [
            "2025-01-27T08:00:00.000000+00:00", // oldest
            "2025-01-27T10:00:00.000000+00:00", // middle
            "2025-01-27T12:00:00.000000+00:00", // newest
        ];

        let mut oldest_id = String::new();
        let mut newest_id = String::new();

        for (i, timestamp) in timestamps.iter().enumerate() {
            let tx_id = format!("tx-{}-{}", i, Uuid::new_v4());
            if i == 0 {
                oldest_id = tx_id.clone();
            }
            if i == 2 {
                newest_id = tx_id.clone();
            }
            let mut tx = create_test_transaction(&tx_id);
            tx.relayer_id = relayer_id.clone();
            tx.status = TransactionStatus::Pending;
            tx.created_at = timestamp.to_string();
            repo.create(tx).await.unwrap();
        }

        // Request just 1 item with oldest_first: true
        let query = PaginationQuery {
            page: 1,
            per_page: 1,
        };
        let result = repo
            .find_by_status_paginated(
                &relayer_id,
                &[TransactionStatus::Pending],
                query.clone(),
                true,
            )
            .await
            .unwrap();

        assert_eq!(result.total, 3);
        assert_eq!(result.items.len(), 1);
        assert_eq!(
            result.items[0].id, oldest_id,
            "With oldest_first=true and per_page=1, should return the oldest transaction"
        );

        // Contrast with oldest_first: false
        let result = repo
            .find_by_status_paginated(&relayer_id, &[TransactionStatus::Pending], query, false)
            .await
            .unwrap();

        assert_eq!(result.items.len(), 1);
        assert_eq!(
            result.items[0].id, newest_id,
            "With oldest_first=false and per_page=1, should return the newest transaction"
        );
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_find_by_nonce() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let random_id2 = Uuid::new_v4().to_string();
        let relayer_id = Uuid::new_v4().to_string();

        let tx1 = create_test_transaction_with_nonce(&random_id, 42, &relayer_id);
        let tx2 = create_test_transaction_with_nonce(&random_id2, 43, &relayer_id);

        repo.create(tx1.clone()).await.unwrap();
        repo.create(tx2).await.unwrap();

        // Test finding existing nonce
        let result = repo.find_by_nonce(&relayer_id, 42).await.unwrap();
        assert!(result.is_some());
        assert_eq!(result.unwrap().id, random_id);

        // Test finding non-existent nonce
        let result = repo.find_by_nonce(&relayer_id, 99).await.unwrap();
        assert!(result.is_none());

        // Test finding nonce for non-existent relayer
        let result = repo.find_by_nonce("non-existent", 42).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_get_nonce_occupancy_mixed_slots() {
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();

        // nonce 10 → Pending (default), nonce 11 → Failed, nonce 12 → empty
        let tx1 = create_test_transaction_with_nonce(&Uuid::new_v4().to_string(), 10, &relayer_id);
        repo.create(tx1).await.unwrap();

        let mut tx2 =
            create_test_transaction_with_nonce(&Uuid::new_v4().to_string(), 11, &relayer_id);
        tx2.status = TransactionStatus::Failed;
        repo.create(tx2).await.unwrap();

        let result = repo.get_nonce_occupancy(&relayer_id, 10, 13).await.unwrap();

        assert_eq!(result.len(), 3);
        assert_eq!(result[0], (10, Some(TransactionStatus::Pending)));
        assert_eq!(result[1], (11, Some(TransactionStatus::Failed)));
        assert_eq!(result[2], (12, None));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_get_nonce_occupancy_empty_range() {
        let repo = setup_test_repo().await;

        let result = repo.get_nonce_occupancy("any-relayer", 5, 5).await.unwrap();
        assert!(result.is_empty());

        let result = repo
            .get_nonce_occupancy("any-relayer", 10, 5)
            .await
            .unwrap();
        assert!(result.is_empty());
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_get_nonce_occupancy_all_empty() {
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();

        // No transactions created — all slots should be None
        let result = repo
            .get_nonce_occupancy(&relayer_id, 100, 103)
            .await
            .unwrap();

        assert_eq!(result.len(), 3);
        assert!(result.iter().all(|(_, status)| status.is_none()));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_update_status() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let tx = create_test_transaction(&random_id);

        repo.create(tx).await.unwrap();
        let updated = repo
            .update_status(random_id.to_string(), TransactionStatus::Confirmed)
            .await
            .unwrap();
        assert_eq!(updated.status, TransactionStatus::Confirmed);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_partial_update() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let tx = create_test_transaction(&random_id);

        repo.create(tx).await.unwrap();

        let update = TransactionUpdateRequest {
            status: Some(TransactionStatus::Sent),
            status_reason: Some("Transaction sent".to_string()),
            sent_at: Some("2025-01-27T16:00:00.000000+00:00".to_string()),
            confirmed_at: None,
            network_data: None,
            hashes: None,
            is_canceled: None,
            priced_at: None,
            noop_count: None,
            delete_at: None,
            metadata: None,
        };

        let updated = repo
            .partial_update(random_id.to_string(), update)
            .await
            .unwrap();
        assert_eq!(updated.status, TransactionStatus::Sent);
        assert_eq!(updated.status_reason, Some("Transaction sent".to_string()));
        assert_eq!(
            updated.sent_at,
            Some("2025-01-27T16:00:00.000000+00:00".to_string())
        );
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_partial_update_confirmed_updates_status_indexes() {
        let repo = setup_test_repo().await;
        let tx_id = Uuid::new_v4().to_string();
        let relayer_id = Uuid::new_v4().to_string();
        let mut tx =
            create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Submitted);
        tx.confirmed_at = None;

        repo.create(tx).await.unwrap();

        let update = TransactionUpdateRequest {
            status: Some(TransactionStatus::Confirmed),
            confirmed_at: Some("2025-01-27T16:00:00.000000+00:00".to_string()),
            ..Default::default()
        };

        repo.partial_update(tx_id.clone(), update).await.unwrap();

        assert!(
            !status_member_exists(&repo, &relayer_id, &TransactionStatus::Submitted, &tx_id).await
        );
        assert!(
            status_member_exists(&repo, &relayer_id, &TransactionStatus::Confirmed, &tx_id).await
        );
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_partial_update_finalization_purges_stale_nonfinal_indexes() {
        let repo = setup_test_repo().await;
        let tx_id = Uuid::new_v4().to_string();
        let relayer_id = Uuid::new_v4().to_string();
        let mut tx =
            create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Submitted);
        tx.confirmed_at = None;

        repo.create(tx).await.unwrap();
        zadd_status_member(
            &repo,
            &relayer_id,
            &TransactionStatus::Sent,
            &tx_id,
            old_status_score(),
        )
        .await;

        let update = TransactionUpdateRequest {
            status: Some(TransactionStatus::Confirmed),
            confirmed_at: Some("2025-01-27T16:00:00.000000+00:00".to_string()),
            ..Default::default()
        };

        repo.partial_update(tx_id.clone(), update).await.unwrap();

        for status in NON_FINAL_STATUS_INDEXES {
            assert!(
                !status_member_exists(&repo, &relayer_id, status, &tx_id).await,
                "transaction should not remain in {status:?}"
            );
        }
        assert!(
            status_member_exists(&repo, &relayer_id, &TransactionStatus::Confirmed, &tx_id).await
        );
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_reconcile_stale_status_indexes_heals_final_status_ghost() {
        let repo = setup_test_repo().await;
        let tx_id = Uuid::new_v4().to_string();
        let relayer_id = Uuid::new_v4().to_string();
        let tx =
            create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Submitted);

        repo.create(tx).await.unwrap();
        let update = TransactionUpdateRequest {
            status: Some(TransactionStatus::Confirmed),
            confirmed_at: Some("2025-01-27T16:00:00.000000+00:00".to_string()),
            ..Default::default()
        };
        repo.partial_update(tx_id.clone(), update).await.unwrap();

        zadd_status_member(
            &repo,
            &relayer_id,
            &TransactionStatus::Submitted,
            &tx_id,
            old_status_score(),
        )
        .await;
        zrem_status_member(&repo, &relayer_id, &TransactionStatus::Confirmed, &tx_id).await;

        let repaired = repo
            .reconcile_stale_status_indexes(&relayer_id)
            .await
            .unwrap();

        assert_eq!(repaired, 1);
        assert!(
            !status_member_exists(&repo, &relayer_id, &TransactionStatus::Submitted, &tx_id).await
        );
        assert!(
            status_member_exists(&repo, &relayer_id, &TransactionStatus::Confirmed, &tx_id).await
        );
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_reconcile_stale_status_indexes_removes_dangling_entry() {
        let repo = setup_test_repo().await;
        let tx_id = Uuid::new_v4().to_string();
        let relayer_id = Uuid::new_v4().to_string();

        zadd_status_member(
            &repo,
            &relayer_id,
            &TransactionStatus::Sent,
            &tx_id,
            old_status_score(),
        )
        .await;

        let repaired = repo
            .reconcile_stale_status_indexes(&relayer_id)
            .await
            .unwrap();

        assert_eq!(repaired, 1);
        assert!(!status_member_exists(&repo, &relayer_id, &TransactionStatus::Sent, &tx_id).await);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_reconcile_stale_status_indexes_skips_young_entry() {
        let repo = setup_test_repo().await;
        let tx_id = Uuid::new_v4().to_string();
        let relayer_id = Uuid::new_v4().to_string();

        zadd_status_member(
            &repo,
            &relayer_id,
            &TransactionStatus::Submitted,
            &tx_id,
            Utc::now().timestamp_millis() as f64,
        )
        .await;

        let repaired = repo
            .reconcile_stale_status_indexes(&relayer_id)
            .await
            .unwrap();

        assert_eq!(repaired, 0);
        assert!(
            status_member_exists(&repo, &relayer_id, &TransactionStatus::Submitted, &tx_id).await
        );
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_reconcile_stale_status_indexes_skips_legit_inflight_entry() {
        let repo = setup_test_repo().await;
        let tx_id = Uuid::new_v4().to_string();
        let relayer_id = Uuid::new_v4().to_string();
        let tx =
            create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Submitted);

        repo.create(tx).await.unwrap();

        let repaired = repo
            .reconcile_stale_status_indexes(&relayer_id)
            .await
            .unwrap();

        assert_eq!(repaired, 0);
        assert!(
            status_member_exists(&repo, &relayer_id, &TransactionStatus::Submitted, &tx_id).await
        );
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_reconcile_removes_final_index_orphan_with_missing_body() {
        let repo = setup_test_repo().await;
        let tx_id = Uuid::new_v4().to_string();
        let relayer_id = Uuid::new_v4().to_string();

        // A body-less dangle in a final index: the body was deleted but its
        // Confirmed entry survived. Nothing but this sweep reaps it.
        zadd_status_member(
            &repo,
            &relayer_id,
            &TransactionStatus::Confirmed,
            &tx_id,
            old_status_score(),
        )
        .await;

        let repaired = repo
            .reconcile_stale_status_indexes(&relayer_id)
            .await
            .unwrap();

        assert_eq!(repaired, 1);
        assert!(
            !status_member_exists(&repo, &relayer_id, &TransactionStatus::Confirmed, &tx_id).await
        );
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_reconcile_keeps_live_final_index_entry() {
        let repo = setup_test_repo().await;
        let tx_id = Uuid::new_v4().to_string();
        let relayer_id = Uuid::new_v4().to_string();
        let tx =
            create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Submitted);

        repo.create(tx).await.unwrap();
        // Finalize with an old confirmed_at so the Confirmed entry falls within
        // the reconcile scan window but keeps a present, matching body.
        let update = TransactionUpdateRequest {
            status: Some(TransactionStatus::Confirmed),
            confirmed_at: Some("2025-01-27T16:00:00.000000+00:00".to_string()),
            ..Default::default()
        };
        repo.partial_update(tx_id.clone(), update).await.unwrap();

        let repaired = repo
            .reconcile_stale_status_indexes(&relayer_id)
            .await
            .unwrap();

        assert_eq!(repaired, 0);
        assert!(
            status_member_exists(&repo, &relayer_id, &TransactionStatus::Confirmed, &tx_id).await
        );
        let body = repo.get_by_id(tx_id.clone()).await.unwrap();
        assert_eq!(body.status, TransactionStatus::Confirmed);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_reconcile_respects_cutoff_for_final_orphan() {
        let repo = setup_test_repo().await;
        let tx_id = Uuid::new_v4().to_string();
        let relayer_id = Uuid::new_v4().to_string();

        // Body-less, but scored just now: below the 1h staleness floor, so the
        // sweep must leave it (a freshly-finalized tx whose body write is racing).
        zadd_status_member(
            &repo,
            &relayer_id,
            &TransactionStatus::Confirmed,
            &tx_id,
            Utc::now().timestamp_millis() as f64,
        )
        .await;

        let repaired = repo
            .reconcile_stale_status_indexes(&relayer_id)
            .await
            .unwrap();

        assert_eq!(repaired, 0);
        assert!(
            status_member_exists(&repo, &relayer_id, &TransactionStatus::Confirmed, &tx_id).await
        );
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_reconcile_final_index_never_zadds() {
        let repo = setup_test_repo().await;
        let tx_id = Uuid::new_v4().to_string();
        let relayer_id = Uuid::new_v4().to_string();

        zadd_status_member(
            &repo,
            &relayer_id,
            &TransactionStatus::Confirmed,
            &tx_id,
            old_status_score(),
        )
        .await;

        let repaired = repo
            .reconcile_stale_status_indexes(&relayer_id)
            .await
            .unwrap();

        assert_eq!(repaired, 1);
        // A final-index orphan is purged, never promoted: the id must not appear
        // in any other status index afterwards.
        for status in ALL_TRANSACTION_STATUSES {
            assert!(
                !status_member_exists(&repo, &relayer_id, status, &tx_id).await,
                "orphan should not have been re-added to {status:?}"
            );
        }
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_reconcile_leaves_present_mismatched_final_body() {
        let repo = setup_test_repo().await;
        let tx_id = Uuid::new_v4().to_string();
        let relayer_id = Uuid::new_v4().to_string();
        let tx =
            create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Submitted);

        repo.create(tx).await.unwrap();
        let update = TransactionUpdateRequest {
            status: Some(TransactionStatus::Failed),
            ..Default::default()
        };
        repo.partial_update(tx_id.clone(), update).await.unwrap();

        // Fabricate a stale entry in a *different* final index than the body's
        // status. The sweep leaves present bodies alone; this self-heals when
        // the tx is deleted at cleanup (remove_all_indexes clears every index).
        zadd_status_member(
            &repo,
            &relayer_id,
            &TransactionStatus::Confirmed,
            &tx_id,
            old_status_score(),
        )
        .await;

        let repaired = repo
            .reconcile_stale_status_indexes(&relayer_id)
            .await
            .unwrap();

        assert_eq!(repaired, 0);
        assert!(
            status_member_exists(&repo, &relayer_id, &TransactionStatus::Confirmed, &tx_id).await
        );
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_partial_update_preserves_large_stellar_i64_fields() {
        // End-to-end regression against a real Redis: large i64/u64 fields
        // (sequence_number, SignedXdr.max_fee, and the memo Id) must survive the
        // partial_update Lua `cjson` decode->encode round-trip. Before the
        // string-serde fix, cjson re-emitted these as floats (e.g.
        // 643918676885760.0) and the read-back failed with "invalid type:
        // floating point, expected i64".
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();
        let tx_id = Uuid::new_v4().to_string();
        // All values exceed 2^32 so they exercise the large-integer path that
        // the pre-fix code corrupted.
        let seq = 643918676885760_i64;
        let max_fee = 549755813888_i64;
        let memo_id = 1099511627776_u64;

        let tx = create_stellar_test_transaction(&tx_id, &relayer_id, seq, max_fee, memo_id);
        repo.create(tx).await.unwrap();

        let update = TransactionUpdateRequest {
            status: Some(TransactionStatus::Sent),
            sent_at: Some("2025-01-27T16:00:00.000000+00:00".to_string()),
            ..Default::default()
        };

        // The Lua script returns the re-encoded JSON; this deserialization is
        // exactly where the float corruption used to blow up.
        let updated = repo.partial_update(tx_id.clone(), update).await.unwrap();
        assert_large_stellar_fields(&updated, seq, max_fee, memo_id);

        // Re-read from Redis to confirm what was actually persisted, not just
        // the script's return value.
        let reloaded = repo.get_by_id(tx_id).await.unwrap();
        assert_large_stellar_fields(&reloaded, seq, max_fee, memo_id);
    }

    fn assert_large_stellar_fields(
        tx: &TransactionRepoModel,
        seq: i64,
        max_fee: i64,
        memo_id: u64,
    ) {
        let stellar = tx.network_data.get_stellar_transaction_data().unwrap();
        assert_eq!(stellar.sequence_number, Some(seq));
        assert_eq!(stellar.memo, Some(MemoSpec::Id { value: memo_id }));
        match stellar.transaction_input {
            TransactionInput::SignedXdr { max_fee: mf, .. } => assert_eq!(mf, max_fee),
            other => panic!("expected SignedXdr, got {other:?}"),
        }
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_set_sent_at() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let tx = create_test_transaction(&random_id);

        repo.create(tx).await.unwrap();
        let updated = repo
            .set_sent_at(
                random_id.to_string(),
                "2025-01-27T16:00:00.000000+00:00".to_string(),
            )
            .await
            .unwrap();
        assert_eq!(
            updated.sent_at,
            Some("2025-01-27T16:00:00.000000+00:00".to_string())
        );
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_set_confirmed_at() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let tx = create_test_transaction(&random_id);

        repo.create(tx).await.unwrap();
        let updated = repo
            .set_confirmed_at(
                random_id.to_string(),
                "2025-01-27T16:00:00.000000+00:00".to_string(),
            )
            .await
            .unwrap();
        assert_eq!(
            updated.confirmed_at,
            Some("2025-01-27T16:00:00.000000+00:00".to_string())
        );
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_update_network_data() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let tx = create_test_transaction(&random_id);

        repo.create(tx).await.unwrap();

        let new_network_data = NetworkTransactionData::Evm(EvmTransactionData {
            gas_price: Some(2000000000),
            gas_limit: Some(42000),
            nonce: Some(2),
            value: U256::from_str("2000000000000000000").unwrap(),
            data: Some("0x1234".to_string()),
            from: "0xNewSender".to_string(),
            to: Some("0xNewRecipient".to_string()),
            chain_id: 1,
            signature: None,
            hash: Some("0xnewhash".to_string()),
            speed: Some(Speed::SafeLow),
            max_fee_per_gas: None,
            max_priority_fee_per_gas: None,
            raw: None,
        });

        let updated = repo
            .update_network_data(random_id.to_string(), new_network_data.clone())
            .await
            .unwrap();
        assert_eq!(
            updated
                .network_data
                .get_evm_transaction_data()
                .unwrap()
                .hash,
            new_network_data.get_evm_transaction_data().unwrap().hash
        );
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_debug_implementation() {
        let repo = setup_test_repo().await;
        let debug_str = format!("{repo:?}");
        assert!(debug_str.contains("RedisTransactionRepository"));
        assert!(debug_str.contains("test_prefix"));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_error_handling_empty_id() {
        let repo = setup_test_repo().await;

        let result = repo.get_by_id("".to_string()).await;
        assert!(matches!(result, Err(RepositoryError::InvalidData(_))));

        let result = repo
            .update("".to_string(), create_test_transaction("test"))
            .await;
        assert!(matches!(result, Err(RepositoryError::InvalidData(_))));

        let result = repo.delete_by_id("".to_string()).await;
        assert!(matches!(result, Err(RepositoryError::InvalidData(_))));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_pagination_validation() {
        let repo = setup_test_repo().await;

        let query = PaginationQuery {
            page: 1,
            per_page: 0,
        };
        let result = repo.list_paginated(query).await;
        assert!(matches!(result, Err(RepositoryError::InvalidData(_))));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_index_consistency() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let relayer_id = Uuid::new_v4().to_string();
        let tx = create_test_transaction_with_nonce(&random_id, 42, &relayer_id);

        // Create transaction
        repo.create(tx.clone()).await.unwrap();

        // Verify it can be found by nonce
        let found = repo.find_by_nonce(&relayer_id, 42).await.unwrap();
        assert!(found.is_some());

        // Update the transaction with a new nonce
        let mut updated_tx = tx.clone();
        if let NetworkTransactionData::Evm(ref mut evm_data) = updated_tx.network_data {
            evm_data.nonce = Some(43);
        }

        repo.update(random_id.to_string(), updated_tx)
            .await
            .unwrap();

        // Verify old nonce index is cleaned up
        let old_nonce_result = repo.find_by_nonce(&relayer_id, 42).await.unwrap();
        assert!(old_nonce_result.is_none());

        // Verify new nonce index works
        let new_nonce_result = repo.find_by_nonce(&relayer_id, 43).await.unwrap();
        assert!(new_nonce_result.is_some());
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_has_entries() {
        let repo = setup_test_repo().await;
        assert!(!repo.has_entries().await.unwrap());

        let tx_id = uuid::Uuid::new_v4().to_string();
        let tx = create_test_transaction(&tx_id);
        repo.create(tx.clone()).await.unwrap();

        assert!(repo.has_entries().await.unwrap());
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_drop_all_entries() {
        let repo = setup_test_repo().await;
        let tx_id = uuid::Uuid::new_v4().to_string();
        let tx = create_test_transaction(&tx_id);
        repo.create(tx.clone()).await.unwrap();
        assert!(repo.has_entries().await.unwrap());

        repo.drop_all_entries().await.unwrap();
        assert!(!repo.has_entries().await.unwrap());
    }

    // Tests for delete_at field setting on final status updates
    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_update_status_sets_delete_at_for_final_statuses() {
        let _lock = ENV_MUTEX.lock().await;

        use chrono::{DateTime, Duration, Utc};
        use std::env;

        // Use a unique test environment variable to avoid conflicts
        env::set_var("TRANSACTION_EXPIRATION_HOURS", "6");

        let repo = setup_test_repo().await;

        let final_statuses = [
            TransactionStatus::Canceled,
            TransactionStatus::Confirmed,
            TransactionStatus::Failed,
            TransactionStatus::Expired,
        ];

        for (i, status) in final_statuses.iter().enumerate() {
            let tx_id = format!("test-final-{}-{}", i, Uuid::new_v4());
            let mut tx = create_test_transaction(&tx_id);

            // Ensure transaction has no delete_at initially and is in pending state
            tx.delete_at = None;
            tx.status = TransactionStatus::Pending;

            repo.create(tx).await.unwrap();

            let before_update = Utc::now();

            // Update to final status
            let updated = repo
                .update_status(tx_id.clone(), status.clone())
                .await
                .unwrap();

            // Should have delete_at set
            assert!(
                updated.delete_at.is_some(),
                "delete_at should be set for status: {status:?}"
            );

            // Verify the timestamp is reasonable (approximately 6 hours from now)
            let delete_at_str = updated.delete_at.unwrap();
            let delete_at = DateTime::parse_from_rfc3339(&delete_at_str)
                .expect("delete_at should be valid RFC3339")
                .with_timezone(&Utc);

            let duration_from_before = delete_at.signed_duration_since(before_update);
            let expected_duration = Duration::hours(6);
            let tolerance = Duration::minutes(5);

            assert!(
                duration_from_before >= expected_duration - tolerance
                    && duration_from_before <= expected_duration + tolerance,
                "delete_at should be approximately 6 hours from now for status: {status:?}. Duration: {duration_from_before:?}"
            );
        }

        // Cleanup
        env::remove_var("TRANSACTION_EXPIRATION_HOURS");
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_update_status_does_not_set_delete_at_for_non_final_statuses() {
        let _lock = ENV_MUTEX.lock().await;

        use std::env;

        env::set_var("TRANSACTION_EXPIRATION_HOURS", "4");

        let repo = setup_test_repo().await;

        let non_final_statuses = [
            TransactionStatus::Pending,
            TransactionStatus::Sent,
            TransactionStatus::Submitted,
            TransactionStatus::Mined,
        ];

        for (i, status) in non_final_statuses.iter().enumerate() {
            let tx_id = format!("test-non-final-{}-{}", i, Uuid::new_v4());
            let mut tx = create_test_transaction(&tx_id);
            tx.delete_at = None;
            tx.status = TransactionStatus::Pending;

            repo.create(tx).await.unwrap();

            // Update to non-final status
            let updated = repo
                .update_status(tx_id.clone(), status.clone())
                .await
                .unwrap();

            // Should NOT have delete_at set
            assert!(
                updated.delete_at.is_none(),
                "delete_at should NOT be set for status: {status:?}"
            );
        }

        // Cleanup
        env::remove_var("TRANSACTION_EXPIRATION_HOURS");
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_partial_update_sets_delete_at_for_final_statuses() {
        let _lock = ENV_MUTEX.lock().await;

        use chrono::{DateTime, Duration, Utc};
        use std::env;

        env::set_var("TRANSACTION_EXPIRATION_HOURS", "8");

        let repo = setup_test_repo().await;
        let tx_id = format!("test-partial-final-{}", Uuid::new_v4());
        let mut tx = create_test_transaction(&tx_id);
        tx.delete_at = None;
        tx.status = TransactionStatus::Pending;

        repo.create(tx).await.unwrap();

        let before_update = Utc::now();

        // Use partial_update to set status to Confirmed (final status)
        let update = TransactionUpdateRequest {
            status: Some(TransactionStatus::Confirmed),
            status_reason: Some("Transaction completed".to_string()),
            confirmed_at: Some("2023-01-01T12:05:00Z".to_string()),
            ..Default::default()
        };

        let updated = repo.partial_update(tx_id.clone(), update).await.unwrap();

        // Should have delete_at set
        assert!(
            updated.delete_at.is_some(),
            "delete_at should be set when updating to Confirmed status"
        );

        // Verify the timestamp is reasonable (approximately 8 hours from now)
        let delete_at_str = updated.delete_at.unwrap();
        let delete_at = DateTime::parse_from_rfc3339(&delete_at_str)
            .expect("delete_at should be valid RFC3339")
            .with_timezone(&Utc);

        let duration_from_before = delete_at.signed_duration_since(before_update);
        let expected_duration = Duration::hours(8);
        let tolerance = Duration::minutes(5);

        assert!(
            duration_from_before >= expected_duration - tolerance
                && duration_from_before <= expected_duration + tolerance,
            "delete_at should be approximately 8 hours from now. Duration: {duration_from_before:?}"
        );

        // Also verify other fields were updated
        assert_eq!(updated.status, TransactionStatus::Confirmed);
        assert_eq!(
            updated.status_reason,
            Some("Transaction completed".to_string())
        );
        assert_eq!(
            updated.confirmed_at,
            Some("2023-01-01T12:05:00Z".to_string())
        );

        // Cleanup
        env::remove_var("TRANSACTION_EXPIRATION_HOURS");
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_update_status_preserves_existing_delete_at() {
        let _lock = ENV_MUTEX.lock().await;

        use std::env;

        env::set_var("TRANSACTION_EXPIRATION_HOURS", "2");

        let repo = setup_test_repo().await;
        let tx_id = format!("test-preserve-delete-at-{}", Uuid::new_v4());
        let mut tx = create_test_transaction(&tx_id);

        // Set an existing delete_at value
        let existing_delete_at = "2025-01-01T12:00:00Z".to_string();
        tx.delete_at = Some(existing_delete_at.clone());
        tx.status = TransactionStatus::Pending;

        repo.create(tx).await.unwrap();

        // Update to final status
        let updated = repo
            .update_status(tx_id.clone(), TransactionStatus::Confirmed)
            .await
            .unwrap();

        // Should preserve the existing delete_at value
        assert_eq!(
            updated.delete_at,
            Some(existing_delete_at),
            "Existing delete_at should be preserved when updating to final status"
        );

        // Cleanup
        env::remove_var("TRANSACTION_EXPIRATION_HOURS");
    }
    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_partial_update_without_status_change_preserves_delete_at() {
        let _lock = ENV_MUTEX.lock().await;

        use std::env;

        env::set_var("TRANSACTION_EXPIRATION_HOURS", "3");

        let repo = setup_test_repo().await;
        let tx_id = format!("test-preserve-no-status-{}", Uuid::new_v4());
        let mut tx = create_test_transaction(&tx_id);
        tx.delete_at = None;
        tx.status = TransactionStatus::Pending;

        repo.create(tx).await.unwrap();

        // First, update to final status to set delete_at
        let updated1 = repo
            .update_status(tx_id.clone(), TransactionStatus::Confirmed)
            .await
            .unwrap();

        assert!(updated1.delete_at.is_some());
        let original_delete_at = updated1.delete_at.clone();

        // Now update other fields without changing status
        let update = TransactionUpdateRequest {
            status: None, // No status change
            status_reason: Some("Updated reason".to_string()),
            confirmed_at: Some("2023-01-01T12:10:00Z".to_string()),
            ..Default::default()
        };

        let updated2 = repo.partial_update(tx_id.clone(), update).await.unwrap();

        // delete_at should be preserved
        assert_eq!(
            updated2.delete_at, original_delete_at,
            "delete_at should be preserved when status is not updated"
        );

        // Other fields should be updated
        assert_eq!(updated2.status, TransactionStatus::Confirmed); // Unchanged
        assert_eq!(updated2.status_reason, Some("Updated reason".to_string()));
        assert_eq!(
            updated2.confirmed_at,
            Some("2023-01-01T12:10:00Z".to_string())
        );

        // Cleanup
        env::remove_var("TRANSACTION_EXPIRATION_HOURS");
    }

    // Tests for delete_by_ids batch delete functionality

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_delete_by_ids_empty_list() {
        let repo = setup_test_repo().await;
        let tx_id = format!("test-empty-{}", Uuid::new_v4());

        // Create a transaction to ensure repo is not empty
        let tx = create_test_transaction(&tx_id);
        repo.create(tx).await.unwrap();

        // Delete with empty list should succeed and not affect existing data
        let result = repo.delete_by_ids(vec![]).await.unwrap();

        assert_eq!(result.deleted_count, 0);
        assert!(result.failed.is_empty());

        // Original transaction should still exist
        assert!(repo.get_by_id(tx_id).await.is_ok());
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_delete_by_ids_single_transaction() {
        let repo = setup_test_repo().await;
        let tx_id = format!("test-single-{}", Uuid::new_v4());

        let tx = create_test_transaction(&tx_id);
        repo.create(tx).await.unwrap();

        let result = repo.delete_by_ids(vec![tx_id.clone()]).await.unwrap();

        assert_eq!(result.deleted_count, 1);
        assert!(result.failed.is_empty());

        // Verify transaction was deleted
        assert!(repo.get_by_id(tx_id).await.is_err());
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_delete_by_ids_multiple_transactions() {
        let repo = setup_test_repo().await;
        let base_id = Uuid::new_v4();

        // Create multiple transactions
        let mut created_ids = Vec::new();
        for i in 1..=5 {
            let tx_id = format!("test-multi-{base_id}-{i}");
            let tx = create_test_transaction(&tx_id);
            repo.create(tx).await.unwrap();
            created_ids.push(tx_id);
        }

        // Delete 3 of them
        let ids_to_delete = vec![
            created_ids[0].clone(),
            created_ids[2].clone(),
            created_ids[4].clone(),
        ];
        let result = repo.delete_by_ids(ids_to_delete).await.unwrap();

        assert_eq!(result.deleted_count, 3);
        assert!(result.failed.is_empty());

        // Verify correct transactions were deleted
        assert!(repo.get_by_id(created_ids[0].clone()).await.is_err());
        assert!(repo.get_by_id(created_ids[1].clone()).await.is_ok()); // Not deleted
        assert!(repo.get_by_id(created_ids[2].clone()).await.is_err());
        assert!(repo.get_by_id(created_ids[3].clone()).await.is_ok()); // Not deleted
        assert!(repo.get_by_id(created_ids[4].clone()).await.is_err());
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_delete_by_ids_nonexistent_transactions() {
        let repo = setup_test_repo().await;
        let base_id = Uuid::new_v4();

        // Try to delete transactions that don't exist
        let ids_to_delete = vec![
            format!("nonexistent-{}-1", base_id),
            format!("nonexistent-{}-2", base_id),
        ];
        let result = repo.delete_by_ids(ids_to_delete.clone()).await.unwrap();

        assert_eq!(result.deleted_count, 0);
        assert_eq!(result.failed.len(), 2);

        // Verify error messages contain the IDs
        let failed_ids: Vec<&String> = result.failed.iter().map(|(id, _)| id).collect();
        assert!(failed_ids.contains(&&ids_to_delete[0]));
        assert!(failed_ids.contains(&&ids_to_delete[1]));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_delete_by_ids_mixed_existing_and_nonexistent() {
        let repo = setup_test_repo().await;
        let base_id = Uuid::new_v4();

        // Create some transactions
        let existing_ids: Vec<String> = (1..=3)
            .map(|i| format!("test-mixed-existing-{base_id}-{i}"))
            .collect();

        for id in &existing_ids {
            let tx = create_test_transaction(id);
            repo.create(tx).await.unwrap();
        }

        let nonexistent_ids: Vec<String> = (1..=2)
            .map(|i| format!("test-mixed-nonexistent-{base_id}-{i}"))
            .collect();

        // Try to delete mix of existing and non-existing
        let ids_to_delete = vec![
            existing_ids[0].clone(),
            nonexistent_ids[0].clone(),
            existing_ids[1].clone(),
            nonexistent_ids[1].clone(),
        ];
        let result = repo.delete_by_ids(ids_to_delete).await.unwrap();

        assert_eq!(result.deleted_count, 2);
        assert_eq!(result.failed.len(), 2);

        // Verify existing transactions were deleted
        assert!(repo.get_by_id(existing_ids[0].clone()).await.is_err());
        assert!(repo.get_by_id(existing_ids[1].clone()).await.is_err());

        // Verify remaining transaction still exists
        assert!(repo.get_by_id(existing_ids[2].clone()).await.is_ok());
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_delete_by_ids_removes_all_indexes() {
        let repo = setup_test_repo().await;
        let relayer_id = format!("relayer-{}", Uuid::new_v4());
        let tx_id = format!("test-indexes-{}", Uuid::new_v4());

        // Create a transaction with specific status
        let mut tx = create_test_transaction(&tx_id);
        tx.relayer_id = relayer_id.clone();
        tx.status = TransactionStatus::Confirmed;
        repo.create(tx).await.unwrap();

        // Verify transaction exists and is indexed
        let found = repo
            .find_by_status(&relayer_id, &[TransactionStatus::Confirmed])
            .await
            .unwrap();
        assert!(found.iter().any(|t| t.id == tx_id));

        // Delete the transaction
        let result = repo.delete_by_ids(vec![tx_id.clone()]).await.unwrap();
        assert_eq!(result.deleted_count, 1);

        // Verify transaction is no longer in status index
        let found_after = repo
            .find_by_status(&relayer_id, &[TransactionStatus::Confirmed])
            .await
            .unwrap();
        assert!(!found_after.iter().any(|t| t.id == tx_id));

        // Verify transaction cannot be found
        assert!(repo.get_by_id(tx_id).await.is_err());
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_delete_by_ids_removes_nonce_index() {
        let repo = setup_test_repo().await;
        let relayer_id = format!("relayer-{}", Uuid::new_v4());
        let tx_id = format!("test-nonce-{}", Uuid::new_v4());
        let nonce = 12345u64;

        // Create a transaction with a specific nonce
        let tx = create_test_transaction_with_nonce(&tx_id, nonce, &relayer_id);
        repo.create(tx).await.unwrap();

        // Verify nonce index works
        let found = repo.find_by_nonce(&relayer_id, nonce).await.unwrap();
        assert!(found.is_some());
        assert_eq!(found.unwrap().id, tx_id);

        // Delete the transaction
        let result = repo.delete_by_ids(vec![tx_id.clone()]).await.unwrap();
        assert_eq!(result.deleted_count, 1);

        // Verify nonce index was cleaned up
        let found_after = repo.find_by_nonce(&relayer_id, nonce).await.unwrap();
        assert!(found_after.is_none());
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_delete_by_ids_large_batch() {
        let repo = setup_test_repo().await;
        let base_id = Uuid::new_v4();

        // Create many transactions to test batch performance
        let count = 50;
        let mut created_ids = Vec::new();

        for i in 0..count {
            let tx_id = format!("test-large-{base_id}-{i}");
            let tx = create_test_transaction(&tx_id);
            repo.create(tx).await.unwrap();
            created_ids.push(tx_id);
        }

        // Delete all of them in one batch
        let result = repo.delete_by_ids(created_ids.clone()).await.unwrap();

        assert_eq!(result.deleted_count, count);
        assert!(result.failed.is_empty());

        // Verify all were deleted
        for id in created_ids {
            assert!(repo.get_by_id(id).await.is_err());
        }
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_delete_by_ids_preserves_other_relayer_transactions() {
        let repo = setup_test_repo().await;
        let relayer_1 = format!("relayer-1-{}", Uuid::new_v4());
        let relayer_2 = format!("relayer-2-{}", Uuid::new_v4());
        let tx_id_1 = format!("tx-relayer-1-{}", Uuid::new_v4());
        let tx_id_2 = format!("tx-relayer-2-{}", Uuid::new_v4());

        // Create transactions for different relayers
        let tx1 = create_test_transaction_with_relayer(&tx_id_1, &relayer_1);
        let tx2 = create_test_transaction_with_relayer(&tx_id_2, &relayer_2);

        repo.create(tx1).await.unwrap();
        repo.create(tx2).await.unwrap();

        // Delete only relayer-1's transaction
        let result = repo.delete_by_ids(vec![tx_id_1.clone()]).await.unwrap();

        assert_eq!(result.deleted_count, 1);

        // relayer-1's transaction should be deleted
        assert!(repo.get_by_id(tx_id_1).await.is_err());

        // relayer-2's transaction should still exist
        let remaining = repo.get_by_id(tx_id_2).await.unwrap();
        assert_eq!(remaining.relayer_id, relayer_2);
    }

    // ── increment_status_check_failures ─────────────────────────────

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_increment_status_check_failures_no_prior_metadata() {
        let _lock = ENV_MUTEX.lock().await;
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();
        let tx_id = Uuid::new_v4().to_string();
        let mut tx =
            create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Sent);
        tx.metadata = None;
        repo.create(tx).await.unwrap();

        let updated = repo.increment_status_check_failures(tx_id).await.unwrap();

        let meta = updated.metadata.expect("metadata should be set");
        assert_eq!(meta.consecutive_failures, 1);
        assert_eq!(meta.total_failures, 1);
        assert_eq!(meta.insufficient_fee_retries, 0);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_increment_status_check_failures_accumulates() {
        let _lock = ENV_MUTEX.lock().await;
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();
        let tx_id = Uuid::new_v4().to_string();
        let tx = create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Sent);
        repo.create(tx).await.unwrap();

        repo.increment_status_check_failures(tx_id.clone())
            .await
            .unwrap();
        repo.increment_status_check_failures(tx_id.clone())
            .await
            .unwrap();
        let updated = repo.increment_status_check_failures(tx_id).await.unwrap();

        let meta = updated.metadata.unwrap();
        assert_eq!(meta.consecutive_failures, 3);
        assert_eq!(meta.total_failures, 3);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_increment_status_check_failures_noop_on_final_state() {
        let _lock = ENV_MUTEX.lock().await;
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();
        let tx_id = Uuid::new_v4().to_string();
        let tx =
            create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Confirmed);
        repo.create(tx).await.unwrap();

        let result = repo.increment_status_check_failures(tx_id).await.unwrap();

        // Should return unchanged — no metadata mutation on final state
        assert!(result.metadata.is_none());
        assert_eq!(result.status, TransactionStatus::Confirmed);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_increment_status_check_failures_not_found() {
        let _lock = ENV_MUTEX.lock().await;
        let repo = setup_test_repo().await;

        let result = repo
            .increment_status_check_failures("nonexistent".to_string())
            .await;

        assert!(matches!(result, Err(RepositoryError::NotFound(_))));
    }

    // ── reset_status_check_consecutive_failures ─────────────────────

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_reset_consecutive_failures() {
        let _lock = ENV_MUTEX.lock().await;
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();
        let tx_id = Uuid::new_v4().to_string();
        let tx = create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Sent);
        repo.create(tx).await.unwrap();

        // Increment a few times first
        repo.increment_status_check_failures(tx_id.clone())
            .await
            .unwrap();
        repo.increment_status_check_failures(tx_id.clone())
            .await
            .unwrap();

        let updated = repo
            .reset_status_check_consecutive_failures(tx_id)
            .await
            .unwrap();

        let meta = updated.metadata.unwrap();
        assert_eq!(meta.consecutive_failures, 0);
        // total_failures should be preserved
        assert_eq!(meta.total_failures, 2);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_reset_consecutive_failures_noop_on_final_state() {
        let _lock = ENV_MUTEX.lock().await;
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();
        let tx_id = Uuid::new_v4().to_string();
        let mut tx =
            create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Failed);
        tx.metadata = Some(crate::models::TransactionMetadata {
            consecutive_failures: 5,
            total_failures: 10,
            insufficient_fee_retries: 0,
            try_again_later_retries: 0,
            nonce_too_high_retries: 0,
            nonce_used_seen_at_block: None,
            nonce_used_seen_at: None,
            accepted_sends: 0,
        });
        repo.create(tx).await.unwrap();

        let result = repo
            .reset_status_check_consecutive_failures(tx_id)
            .await
            .unwrap();

        // Should return unchanged on final state
        let meta = result.metadata.unwrap();
        assert_eq!(meta.consecutive_failures, 5);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_reset_consecutive_failures_not_found() {
        let _lock = ENV_MUTEX.lock().await;
        let repo = setup_test_repo().await;

        let result = repo
            .reset_status_check_consecutive_failures("nonexistent".to_string())
            .await;

        assert!(matches!(result, Err(RepositoryError::NotFound(_))));
    }

    // ── metadata patches keep breaker counters ──────────────────────

    fn breaker_meta(consecutive: u32, total: u32) -> crate::models::TransactionMetadata {
        crate::models::TransactionMetadata {
            consecutive_failures: consecutive,
            total_failures: total,
            ..Default::default()
        }
    }

    /// A reset lands between a sender's snapshot and its metadata patch: the
    /// patch must not restore the old consecutive count.
    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_metadata_patch_keeps_reset_counter() {
        let _lock = ENV_MUTEX.lock().await;
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();
        let tx_id = Uuid::new_v4().to_string();
        let mut tx =
            create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Submitted);
        tx.metadata = Some(breaker_meta(24, 40));
        repo.create(tx).await.unwrap();
        let snapshot = repo.get_by_id(tx_id.clone()).await.unwrap();

        repo.reset_status_check_consecutive_failures(tx_id.clone())
            .await
            .unwrap();

        let mut meta = snapshot.metadata.clone().unwrap();
        meta.nonce_too_high_retries = 3;
        let updated = repo
            .partial_update_if_version(
                tx_id.clone(),
                snapshot.version,
                TransactionUpdateRequest {
                    metadata: Some(meta),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        for stored in [updated, repo.get_by_id(tx_id).await.unwrap()] {
            let meta = stored.metadata.unwrap();
            assert_eq!(meta.consecutive_failures, 0);
            assert_eq!(meta.total_failures, 40);
            assert_eq!(meta.nonce_too_high_retries, 3);
        }
    }

    /// An increment between snapshot and patch survives the patch.
    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_metadata_patch_keeps_incremented_counters() {
        let _lock = ENV_MUTEX.lock().await;
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();
        let tx_id = Uuid::new_v4().to_string();
        let mut tx =
            create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Submitted);
        tx.metadata = Some(breaker_meta(24, 40));
        repo.create(tx).await.unwrap();
        let snapshot = repo.get_by_id(tx_id.clone()).await.unwrap();

        repo.increment_status_check_failures(tx_id.clone())
            .await
            .unwrap();

        repo.partial_update_if_version(
            tx_id.clone(),
            snapshot.version,
            TransactionUpdateRequest {
                metadata: snapshot.metadata.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let meta = repo.get_by_id(tx_id).await.unwrap().metadata.unwrap();
        assert_eq!(meta.consecutive_failures, 25);
        assert_eq!(meta.total_failures, 41);
    }

    /// A record with no stored metadata keeps zero counters whatever the
    /// patch carries.
    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_metadata_patch_on_record_without_metadata() {
        let _lock = ENV_MUTEX.lock().await;
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();
        let tx_id = Uuid::new_v4().to_string();
        let mut tx =
            create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Submitted);
        tx.metadata = None;
        repo.create(tx).await.unwrap();

        let mut meta = breaker_meta(7, 9);
        meta.nonce_too_high_retries = 2;
        repo.partial_update(
            tx_id.clone(),
            TransactionUpdateRequest {
                metadata: Some(meta),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let meta = repo.get_by_id(tx_id).await.unwrap().metadata.unwrap();
        assert_eq!(meta.consecutive_failures, 0);
        assert_eq!(meta.total_failures, 0);
        assert_eq!(meta.nonce_too_high_retries, 2);
    }

    // ── record_stellar_insufficient_fee_retry ───────────────────────

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_record_insufficient_fee_retry() {
        let _lock = ENV_MUTEX.lock().await;
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();
        let tx_id = Uuid::new_v4().to_string();
        let mut tx =
            create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Sent);
        tx.sent_at = None;
        repo.create(tx).await.unwrap();

        let updated = repo
            .record_stellar_insufficient_fee_retry(tx_id, "2025-03-18T10:00:00Z".to_string())
            .await
            .unwrap();

        assert_eq!(updated.sent_at.as_deref(), Some("2025-03-18T10:00:00Z"));
        let meta = updated.metadata.unwrap();
        assert_eq!(meta.insufficient_fee_retries, 1);
        assert_eq!(meta.consecutive_failures, 0);
        assert_eq!(meta.total_failures, 0);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_record_insufficient_fee_retry_accumulates() {
        let _lock = ENV_MUTEX.lock().await;
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();
        let tx_id = Uuid::new_v4().to_string();
        let tx = create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Sent);
        repo.create(tx).await.unwrap();

        repo.record_stellar_insufficient_fee_retry(
            tx_id.clone(),
            "2025-03-18T10:00:00Z".to_string(),
        )
        .await
        .unwrap();

        let updated = repo
            .record_stellar_insufficient_fee_retry(tx_id, "2025-03-18T10:01:00Z".to_string())
            .await
            .unwrap();

        assert_eq!(updated.sent_at.as_deref(), Some("2025-03-18T10:01:00Z"));
        let meta = updated.metadata.unwrap();
        assert_eq!(meta.insufficient_fee_retries, 2);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_record_insufficient_fee_retry_noop_on_final_state() {
        let _lock = ENV_MUTEX.lock().await;
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();
        let tx_id = Uuid::new_v4().to_string();
        let mut tx =
            create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Confirmed);
        tx.sent_at = Some("old-time".to_string());
        repo.create(tx).await.unwrap();

        let result = repo
            .record_stellar_insufficient_fee_retry(tx_id, "new-time".to_string())
            .await
            .unwrap();

        // Should return unchanged on final state
        assert_eq!(result.sent_at.as_deref(), Some("old-time"));
        assert!(result.metadata.is_none());
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_record_insufficient_fee_retry_not_found() {
        let _lock = ENV_MUTEX.lock().await;
        let repo = setup_test_repo().await;

        let result = repo
            .record_stellar_insufficient_fee_retry(
                "nonexistent".to_string(),
                "2025-03-18T10:00:00Z".to_string(),
            )
            .await;

        assert!(matches!(result, Err(RepositoryError::NotFound(_))));
    }

    // ── record_stellar_try_again_later_retry ────────────────────────

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_record_try_again_later_retry() {
        let _lock = ENV_MUTEX.lock().await;
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();
        let tx_id = Uuid::new_v4().to_string();
        let mut tx =
            create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Sent);
        tx.sent_at = None;
        repo.create(tx).await.unwrap();

        let updated = repo
            .record_stellar_try_again_later_retry(tx_id, "2025-03-18T10:00:00Z".to_string())
            .await
            .unwrap();

        assert_eq!(updated.sent_at.as_deref(), Some("2025-03-18T10:00:00Z"));
        let meta = updated.metadata.unwrap();
        assert_eq!(meta.try_again_later_retries, 1);
        assert_eq!(meta.consecutive_failures, 0);
        assert_eq!(meta.total_failures, 0);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_record_try_again_later_retry_accumulates() {
        let _lock = ENV_MUTEX.lock().await;
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();
        let tx_id = Uuid::new_v4().to_string();
        let tx = create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Sent);
        repo.create(tx).await.unwrap();

        repo.record_stellar_try_again_later_retry(
            tx_id.clone(),
            "2025-03-18T10:00:00Z".to_string(),
        )
        .await
        .unwrap();

        let updated = repo
            .record_stellar_try_again_later_retry(tx_id, "2025-03-18T10:01:00Z".to_string())
            .await
            .unwrap();

        assert_eq!(updated.sent_at.as_deref(), Some("2025-03-18T10:01:00Z"));
        let meta = updated.metadata.unwrap();
        assert_eq!(meta.try_again_later_retries, 2);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_record_try_again_later_retry_noop_on_final_state() {
        let _lock = ENV_MUTEX.lock().await;
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();
        let tx_id = Uuid::new_v4().to_string();
        let mut tx =
            create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Confirmed);
        tx.sent_at = Some("old-time".to_string());
        repo.create(tx).await.unwrap();

        let result = repo
            .record_stellar_try_again_later_retry(tx_id, "new-time".to_string())
            .await
            .unwrap();

        // Should return unchanged on final state
        assert_eq!(result.sent_at.as_deref(), Some("old-time"));
        assert!(result.metadata.is_none());
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_record_try_again_later_retry_not_found() {
        let _lock = ENV_MUTEX.lock().await;
        let repo = setup_test_repo().await;

        let result = repo
            .record_stellar_try_again_later_retry(
                "nonexistent".to_string(),
                "2025-03-18T10:00:00Z".to_string(),
            )
            .await;

        assert!(matches!(result, Err(RepositoryError::NotFound(_))));
    }

    // ── metadata preservation across operations ─────────────────────

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_increment_failures_preserves_try_again_later_retries() {
        let _lock = ENV_MUTEX.lock().await;
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();
        let tx_id = Uuid::new_v4().to_string();
        let tx = create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Sent);
        repo.create(tx).await.unwrap();

        // Set try_again_later_retries = 1
        repo.record_stellar_try_again_later_retry(
            tx_id.clone(),
            "2025-03-18T10:00:00Z".to_string(),
        )
        .await
        .unwrap();

        // Now increment failures — should NOT clobber try_again_later_retries
        let updated = repo.increment_status_check_failures(tx_id).await.unwrap();

        let meta = updated.metadata.unwrap();
        assert_eq!(
            meta.try_again_later_retries, 1,
            "try_again_later_retries must survive increment_status_check_failures"
        );
        assert_eq!(meta.consecutive_failures, 1);
        assert_eq!(meta.total_failures, 1);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_increment_failures_preserves_insufficient_fee_retries() {
        let _lock = ENV_MUTEX.lock().await;
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();
        let tx_id = Uuid::new_v4().to_string();
        let tx = create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Sent);
        repo.create(tx).await.unwrap();

        // Set insufficient_fee_retries = 1
        repo.record_stellar_insufficient_fee_retry(
            tx_id.clone(),
            "2025-03-18T10:00:00Z".to_string(),
        )
        .await
        .unwrap();

        // Now increment failures — should NOT clobber insufficient_fee_retries
        let updated = repo.increment_status_check_failures(tx_id).await.unwrap();

        let meta = updated.metadata.unwrap();
        assert_eq!(
            meta.insufficient_fee_retries, 1,
            "insufficient_fee_retries must survive increment_status_check_failures"
        );
        assert_eq!(meta.consecutive_failures, 1);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_reset_failures_preserves_retry_counters() {
        let _lock = ENV_MUTEX.lock().await;
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();
        let tx_id = Uuid::new_v4().to_string();
        let tx = create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Sent);
        repo.create(tx).await.unwrap();

        // Set both retry counters
        repo.record_stellar_try_again_later_retry(
            tx_id.clone(),
            "2025-03-18T10:00:00Z".to_string(),
        )
        .await
        .unwrap();
        repo.record_stellar_insufficient_fee_retry(
            tx_id.clone(),
            "2025-03-18T10:01:00Z".to_string(),
        )
        .await
        .unwrap();

        // Increment then reset consecutive failures
        repo.increment_status_check_failures(tx_id.clone())
            .await
            .unwrap();
        let updated = repo
            .reset_status_check_consecutive_failures(tx_id)
            .await
            .unwrap();

        let meta = updated.metadata.unwrap();
        assert_eq!(meta.consecutive_failures, 0);
        assert_eq!(meta.total_failures, 1);
        assert_eq!(
            meta.try_again_later_retries, 1,
            "try_again_later_retries must survive reset"
        );
        assert_eq!(
            meta.insufficient_fee_retries, 1,
            "insufficient_fee_retries must survive reset"
        );
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_fee_and_try_again_later_retries_independent() {
        let _lock = ENV_MUTEX.lock().await;
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();
        let tx_id = Uuid::new_v4().to_string();
        let tx = create_test_transaction_with_status(&tx_id, &relayer_id, TransactionStatus::Sent);
        repo.create(tx).await.unwrap();

        // Set try_again_later_retries = 2
        repo.record_stellar_try_again_later_retry(
            tx_id.clone(),
            "2025-03-18T10:00:00Z".to_string(),
        )
        .await
        .unwrap();
        repo.record_stellar_try_again_later_retry(
            tx_id.clone(),
            "2025-03-18T10:01:00Z".to_string(),
        )
        .await
        .unwrap();

        // Set insufficient_fee_retries = 1 — should NOT clobber try_again_later_retries
        let updated = repo
            .record_stellar_insufficient_fee_retry(tx_id, "2025-03-18T10:02:00Z".to_string())
            .await
            .unwrap();

        let meta = updated.metadata.unwrap();
        assert_eq!(
            meta.try_again_later_retries, 2,
            "try_again_later_retries must survive insufficient_fee_retry"
        );
        assert_eq!(meta.insufficient_fee_retries, 1);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_get_transaction_on_primary() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let tx = create_test_transaction(&random_id);

        repo.create(tx.clone()).await.unwrap();
        let stored = repo
            .get_by_id_on_primary(random_id.to_string())
            .await
            .unwrap();

        assert_eq!(stored.id, tx.id);
        assert_eq!(stored.relayer_id, tx.relayer_id);
    }

    fn test_idempotency_record(fingerprint: &str, tx_id: &str) -> IdempotencyRecord {
        IdempotencyRecord {
            fingerprint: fingerprint.to_string(),
            tx_id: tx_id.to_string(),
            created_at: Utc::now().to_rfc3339(),
        }
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_reserve_idempotency_key_returns_true_then_false() {
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();
        let key = Uuid::new_v4().to_string();
        let record = test_idempotency_record("fp-1", "tx-1");

        assert!(repo
            .reserve_idempotency_key(&relayer_id, &key, &record, 3600)
            .await
            .unwrap());
        assert!(!repo
            .reserve_idempotency_key(&relayer_id, &key, &record, 3600)
            .await
            .unwrap());
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_get_idempotency_record_returns_record() {
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();
        let key = Uuid::new_v4().to_string();
        let record = test_idempotency_record("fp-1", "tx-1");

        repo.reserve_idempotency_key(&relayer_id, &key, &record, 3600)
            .await
            .unwrap();

        let stored = repo
            .get_idempotency_record(&relayer_id, &key)
            .await
            .unwrap()
            .expect("record should exist");
        assert_eq!(stored, record);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_release_idempotency_key_if_unused_deletes_when_tx_absent() {
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();
        let key = Uuid::new_v4().to_string();
        let tx_id = Uuid::new_v4().to_string();

        repo.reserve_idempotency_key(
            &relayer_id,
            &key,
            &test_idempotency_record("fp-1", &tx_id),
            3600,
        )
        .await
        .unwrap();

        assert!(repo
            .release_idempotency_key_if_unused(&relayer_id, &key, &tx_id)
            .await
            .unwrap());
        assert!(repo
            .get_idempotency_record(&relayer_id, &key)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_release_idempotency_key_if_unused_keeps_other_reservation() {
        let repo = setup_test_repo().await;
        let relayer_id = Uuid::new_v4().to_string();
        let key = Uuid::new_v4().to_string();

        repo.reserve_idempotency_key(
            &relayer_id,
            &key,
            &test_idempotency_record("fp-1", "tx-new"),
            3600,
        )
        .await
        .unwrap();

        assert!(!repo
            .release_idempotency_key_if_unused(&relayer_id, &key, "tx-old")
            .await
            .unwrap());
        assert!(repo
            .get_idempotency_record(&relayer_id, &key)
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_release_idempotency_key_if_unused_keeps_key_when_tx_stored() {
        let repo = setup_test_repo().await;
        let key = Uuid::new_v4().to_string();
        let tx_id = Uuid::new_v4().to_string();
        let tx = create_test_transaction(&tx_id);
        let relayer_id = tx.relayer_id.clone();

        repo.reserve_idempotency_key(
            &relayer_id,
            &key,
            &test_idempotency_record("fp-1", &tx_id),
            3600,
        )
        .await
        .unwrap();
        repo.create(tx).await.unwrap();

        assert!(!repo
            .release_idempotency_key_if_unused(&relayer_id, &key, &tx_id)
            .await
            .unwrap());
        assert!(repo
            .get_idempotency_record(&relayer_id, &key)
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn version_guard_rejects_stale_patch() {
        let repo = setup_test_repo().await;
        let tx = repo
            .create(create_test_transaction("version-conflict"))
            .await
            .unwrap();
        let patch = TransactionUpdateRequest {
            status_reason: Some("winner".into()),
            ..Default::default()
        };
        let winner = repo
            .partial_update_if_version(tx.id.clone(), 0, patch)
            .await
            .unwrap();
        assert_eq!(winner.version, 1);
        let result = repo
            .partial_update_if_version(
                tx.id.clone(),
                0,
                TransactionUpdateRequest {
                    status: Some(TransactionStatus::Failed),
                    ..Default::default()
                },
            )
            .await;
        assert!(matches!(
            result,
            Err(RepositoryError::ConcurrentUpdateConflict(_))
        ));
        let stored = repo.get_by_id(tx.id).await.unwrap();
        assert_eq!(stored.status, tx.status);
        assert_eq!(stored.status_reason.as_deref(), Some("winner"));
        assert_eq!(stored.version, 1);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn plain_patch_increments_version() {
        let repo = setup_test_repo().await;
        let tx = repo
            .create(create_test_transaction("version-plain"))
            .await
            .unwrap();
        let updated = repo
            .partial_update(tx.id, TransactionUpdateRequest::default())
            .await
            .unwrap();
        assert_eq!(updated.version, 1);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn failure_counters_preserve_version() {
        let repo = setup_test_repo().await;
        let tx = repo
            .create(create_test_transaction("version-counters"))
            .await
            .unwrap();
        let tx = repo
            .partial_update(tx.id, TransactionUpdateRequest::default())
            .await
            .unwrap();
        repo.increment_status_check_failures(tx.id.clone())
            .await
            .unwrap();
        let counted = repo.get_by_id(tx.id.clone()).await.unwrap();
        assert_eq!(counted.version, tx.version);
        assert_eq!(counted.metadata.unwrap().consecutive_failures, 1);
        repo.reset_status_check_consecutive_failures(tx.id.clone())
            .await
            .unwrap();
        let reset = repo.get_by_id(tx.id).await.unwrap();
        assert_eq!(reset.version, tx.version);
        assert_eq!(reset.metadata.unwrap().consecutive_failures, 0);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn version_guard_preserves_final_status() {
        let repo = setup_test_repo().await;
        let mut tx = create_test_transaction("version-final");
        tx.status = TransactionStatus::Failed;
        let tx = repo.create(tx).await.unwrap();
        let updated = repo
            .partial_update_if_version(
                tx.id,
                0,
                TransactionUpdateRequest {
                    status: Some(TransactionStatus::Sent),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(updated.status, TransactionStatus::Failed);
        assert_eq!(updated.version, 0);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn stale_patch_does_not_change_indexes() {
        let repo = setup_test_repo().await;
        let tx = repo
            .create(create_test_transaction("version-index"))
            .await
            .unwrap();
        repo.partial_update(tx.id.clone(), TransactionUpdateRequest::default())
            .await
            .unwrap();
        let mut data = tx.network_data.get_evm_transaction_data().unwrap();
        data.nonce = Some(99);
        let result = repo
            .partial_update_if_version(
                tx.id.clone(),
                0,
                TransactionUpdateRequest {
                    network_data: Some(NetworkTransactionData::Evm(data)),
                    status: Some(TransactionStatus::Failed),
                    ..Default::default()
                },
            )
            .await;
        assert!(matches!(
            result,
            Err(RepositoryError::ConcurrentUpdateConflict(_))
        ));
        assert!(repo
            .find_by_nonce_on_primary(&tx.relayer_id, 99)
            .await
            .unwrap()
            .is_none());
        assert!(repo
            .find_by_nonce_on_primary(&tx.relayer_id, 1)
            .await
            .unwrap()
            .is_some());
        assert!(status_member_exists(&repo, &tx.relayer_id, &tx.status, &tx.id).await);
        assert!(
            !status_member_exists(&repo, &tx.relayer_id, &TransactionStatus::Failed, &tx.id).await
        );
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn legacy_record_starts_at_version_zero() {
        let repo = setup_test_repo().await;
        let tx = repo
            .create(create_test_transaction("version-legacy"))
            .await
            .unwrap();
        let mut value = serde_json::to_value(&tx).unwrap();
        value.as_object_mut().unwrap().remove("version");
        let mut conn = repo
            .get_connection(repo.connections.primary(), "legacy")
            .await
            .unwrap();
        conn.set::<_, _, ()>(repo.tx_key(&tx.relayer_id, &tx.id), value.to_string())
            .await
            .unwrap();
        assert_eq!(
            repo.get_by_id_on_primary(tx.id.clone())
                .await
                .unwrap()
                .version,
            0
        );
        assert_eq!(
            repo.partial_update_if_version(tx.id, 0, TransactionUpdateRequest::default())
                .await
                .unwrap()
                .version,
            1
        );
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn lost_presign_reply_is_applied_and_claim_visible() {
        let repo = setup_test_repo().await;
        let mut tx = create_test_transaction("version-lost-reply");
        let mut data = tx.network_data.get_evm_transaction_data().unwrap();
        data.nonce = None;
        tx.network_data = NetworkTransactionData::Evm(data.clone());
        let tx = repo.create(tx).await.unwrap();
        data.nonce = Some(7);
        DISCARD_PATCH_REPLY.with(|flag| flag.set(true));
        let result = repo
            .partial_update_if_version(
                tx.id.clone(),
                0,
                TransactionUpdateRequest {
                    network_data: Some(NetworkTransactionData::Evm(data)),
                    ..Default::default()
                },
            )
            .await;
        // The retry recognises its own applied write.
        assert_eq!(result.unwrap().version, 1);
        let stored = repo
            .find_by_nonce_on_primary(&tx.relayer_id, 7)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.id, tx.id);
        assert_eq!(stored.version, 1);
        assert_eq!(stored.status, TransactionStatus::Pending);
        assert_eq!(
            repo.get_nonce_occupancy(&tx.relayer_id, 7, 8)
                .await
                .unwrap(),
            vec![(7, Some(TransactionStatus::Pending))]
        );
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn failed_index_refresh_returns_applied_release() {
        let repo = setup_test_repo().await;
        let tx = repo
            .create(create_test_transaction("version-index-refresh"))
            .await
            .unwrap();
        let NetworkTransactionData::Evm(mut data) = tx.network_data.clone() else {
            panic!("evm test transaction");
        };
        let new_nonce = data.nonce.unwrap_or(0) + 1000;
        data.nonce = Some(new_nonce);
        FAIL_PATCH_INDEXES.with(|flag| flag.set(true));
        // A release write that also moves the nonce: its caller sends only on Ok.
        let released = repo
            .partial_update_if_version(
                tx.id.clone(),
                0,
                TransactionUpdateRequest {
                    status: Some(TransactionStatus::Submitted),
                    network_data: Some(NetworkTransactionData::Evm(data)),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        // The refresh never ran; the script alone indexed the new nonce.
        let by_nonce = repo
            .find_by_nonce_on_primary(&tx.relayer_id, new_nonce)
            .await
            .unwrap()
            .expect("nonce indexed by the patch script");
        assert_eq!(by_nonce.id, tx.id);
        assert_eq!(released.status, TransactionStatus::Submitted);
        assert_eq!(released.version, 1);
        let stored = repo.get_by_id_on_primary(tx.id.clone()).await.unwrap();
        assert_eq!(stored.version, 1);
        assert_eq!(stored.status, TransactionStatus::Submitted);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn lost_final_reply_returns_applied_write() {
        let repo = setup_test_repo().await;
        let tx = repo
            .create(create_test_transaction("version-lost-final"))
            .await
            .unwrap();
        DISCARD_PATCH_REPLY.with(|flag| flag.set(true));
        let updated = repo
            .partial_update_if_version(
                tx.id.clone(),
                0,
                TransactionUpdateRequest {
                    status: Some(TransactionStatus::Failed),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(updated.status, TransactionStatus::Failed);
        assert_eq!(updated.version, 1);

        // Another writer's write clears the token: the same stale version conflicts.
        repo.partial_update(tx.id.clone(), TransactionUpdateRequest::default())
            .await
            .unwrap();
        let result = repo
            .partial_update_if_version(tx.id, 1, TransactionUpdateRequest::default())
            .await;
        assert!(matches!(
            result,
            Err(RepositoryError::ConcurrentUpdateConflict(_))
        ));
    }
}
