//! Transaction Counter Repository Module
//!
//! This module provides the transaction counter repository layer for the OpenZeppelin Relayer service.
//! It implements specialized counters for tracking transaction nonces and sequence numbers
//! across different blockchain networks, supporting both in-memory and Redis-backed storage.
//!
//! ## Repository Implementations
//!
//! - [`InMemoryTransactionCounter`]: Fast in-memory storage using DashMap for concurrency
//! - [`RedisTransactionCounter`]: Redis-backed storage for production environments
//!
//! ## Counter Operations
//!
//! The transaction counter supports several key operations:
//!
//! - **Get**: Retrieve current counter value
//! - **Get and Increment**: Atomically get current value and increment
//! - **Decrement**: Decrement counter (for rollbacks)
//! - **Set**: Set counter to specific value
//!
pub mod transaction_counter_in_memory;
pub mod transaction_counter_redis;

use crate::utils::RedisConnections;
pub use transaction_counter_in_memory::InMemoryTransactionCounter;
pub use transaction_counter_redis::RedisTransactionCounter;

use async_trait::async_trait;
use serde::Serialize;
use std::sync::Arc;
use thiserror::Error;

#[cfg(test)]
use mockall::automock;

use crate::models::RepositoryError;

#[derive(Error, Debug, Serialize)]
pub enum TransactionCounterError {
    #[error("No sequence found for relayer {relayer_id} and address {address}")]
    SequenceNotFound { relayer_id: String, address: String },
    #[error("Counter not found for {0}")]
    NotFound(String),
}

#[allow(dead_code)]
#[async_trait]
#[cfg_attr(test, automock)]
pub trait TransactionCounterTrait {
    async fn get(&self, relayer_id: &str, address: &str) -> Result<Option<u64>, RepositoryError>;

    /// Reserve only the observed chain head. A concurrent allocation or a
    /// stale head must leave the counter unchanged. Never rewind a counter.
    /// Returns `Ok(true)` after reserving the head or `Ok(false)` if the
    /// counter is already ahead.
    ///
    /// # Errors
    ///
    /// Returns an error on nonce overflow or a repository failure.
    async fn try_reserve_head(
        &self,
        relayer_id: &str,
        address: &str,
        head: u64,
    ) -> Result<bool, RepositoryError>;

    async fn get_and_increment(
        &self,
        relayer_id: &str,
        address: &str,
    ) -> Result<u64, RepositoryError>;

    async fn decrement(&self, relayer_id: &str, address: &str) -> Result<u64, RepositoryError>;

    /// Blind unconditional write of the counter to `value`.
    ///
    /// This overwrites the counter regardless of its current value. Production code should
    /// prefer `sync_floor` (to atomically raise the counter) or `set_if_equals` (to atomically
    /// lower it under a compare-and-set guard); `set` is intended for tests and bootstrap.
    async fn set(&self, relayer_id: &str, address: &str, value: u64)
        -> Result<(), RepositoryError>;

    /// Monotonically raise the counter to `floor` only if the current value is lower.
    ///
    /// Used for race-safe bad-sequence recovery: the live chain sequence is treated as a
    /// floor, never as the authoritative next assignment, so concurrent allocations that
    /// have already advanced the counter beyond `floor` are never rewound. Returns the
    /// effective value after the operation (always `>= floor`).
    async fn sync_floor(
        &self,
        relayer_id: &str,
        address: &str,
        floor: u64,
    ) -> Result<u64, RepositoryError>;

    /// Atomic compare-and-set used for rewind/rollback.
    ///
    /// Sets the counter to `value` only if the current value equals `expected` AND
    /// `value < expected`, guarding against clobbering a counter that has moved on
    /// since it was last observed. Returns whether the write applied. A missing key
    /// is a no-op and returns `false`.
    async fn set_if_equals(
        &self,
        relayer_id: &str,
        address: &str,
        expected: u64,
        value: u64,
    ) -> Result<bool, RepositoryError>;

    /// Remove all stored counter entries from the underlying backend.
    /// Intended for startup reset flows when `RESET_STORAGE_ON_START` is enabled.
    async fn drop_all_entries(&self) -> Result<(), RepositoryError>;
}

/// Enum wrapper for different transaction counter repository implementations
#[derive(Debug, Clone)]
pub enum TransactionCounterRepositoryStorage {
    InMemory(InMemoryTransactionCounter),
    Redis(RedisTransactionCounter),
}

impl TransactionCounterRepositoryStorage {
    pub fn new_in_memory() -> Self {
        Self::InMemory(InMemoryTransactionCounter::new())
    }
    pub fn new_redis(
        connections: Arc<RedisConnections>,
        key_prefix: String,
    ) -> Result<Self, RepositoryError> {
        Ok(Self::Redis(RedisTransactionCounter::new(
            connections,
            key_prefix,
        )?))
    }
}

#[async_trait]
impl TransactionCounterTrait for TransactionCounterRepositoryStorage {
    async fn get(&self, relayer_id: &str, address: &str) -> Result<Option<u64>, RepositoryError> {
        match self {
            TransactionCounterRepositoryStorage::InMemory(counter) => {
                counter.get(relayer_id, address).await
            }
            TransactionCounterRepositoryStorage::Redis(counter) => {
                counter.get(relayer_id, address).await
            }
        }
    }

    async fn try_reserve_head(
        &self,
        relayer_id: &str,
        address: &str,
        head: u64,
    ) -> Result<bool, RepositoryError> {
        match self {
            Self::InMemory(counter) => counter.try_reserve_head(relayer_id, address, head).await,
            Self::Redis(counter) => counter.try_reserve_head(relayer_id, address, head).await,
        }
    }

    async fn get_and_increment(
        &self,
        relayer_id: &str,
        address: &str,
    ) -> Result<u64, RepositoryError> {
        match self {
            TransactionCounterRepositoryStorage::InMemory(counter) => {
                counter.get_and_increment(relayer_id, address).await
            }
            TransactionCounterRepositoryStorage::Redis(counter) => {
                counter.get_and_increment(relayer_id, address).await
            }
        }
    }

    async fn decrement(&self, relayer_id: &str, address: &str) -> Result<u64, RepositoryError> {
        match self {
            TransactionCounterRepositoryStorage::InMemory(counter) => {
                counter.decrement(relayer_id, address).await
            }
            TransactionCounterRepositoryStorage::Redis(counter) => {
                counter.decrement(relayer_id, address).await
            }
        }
    }

    async fn set(
        &self,
        relayer_id: &str,
        address: &str,
        value: u64,
    ) -> Result<(), RepositoryError> {
        match self {
            TransactionCounterRepositoryStorage::InMemory(counter) => {
                counter.set(relayer_id, address, value).await
            }
            TransactionCounterRepositoryStorage::Redis(counter) => {
                counter.set(relayer_id, address, value).await
            }
        }
    }

    async fn sync_floor(
        &self,
        relayer_id: &str,
        address: &str,
        floor: u64,
    ) -> Result<u64, RepositoryError> {
        match self {
            TransactionCounterRepositoryStorage::InMemory(counter) => {
                counter.sync_floor(relayer_id, address, floor).await
            }
            TransactionCounterRepositoryStorage::Redis(counter) => {
                counter.sync_floor(relayer_id, address, floor).await
            }
        }
    }

    async fn set_if_equals(
        &self,
        relayer_id: &str,
        address: &str,
        expected: u64,
        value: u64,
    ) -> Result<bool, RepositoryError> {
        match self {
            TransactionCounterRepositoryStorage::InMemory(counter) => {
                counter
                    .set_if_equals(relayer_id, address, expected, value)
                    .await
            }
            TransactionCounterRepositoryStorage::Redis(counter) => {
                counter
                    .set_if_equals(relayer_id, address, expected, value)
                    .await
            }
        }
    }

    async fn drop_all_entries(&self) -> Result<(), RepositoryError> {
        match self {
            TransactionCounterRepositoryStorage::InMemory(counter) => {
                counter.drop_all_entries().await
            }
            TransactionCounterRepositoryStorage::Redis(counter) => counter.drop_all_entries().await,
        }
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[tokio::test]
    async fn only_one_prepare_can_reserve_a_given_head() {
        let repo = TransactionCounterRepositoryStorage::new_in_memory();
        let (first, second) = tokio::join!(
            repo.try_reserve_head("r", "sender", 7),
            repo.try_reserve_head("r", "sender", 7),
        );
        assert_ne!(first.unwrap(), second.unwrap());
        assert!(!repo.try_reserve_head("r", "sender", 6).await.unwrap());
        assert_eq!(repo.get("r", "sender").await.unwrap(), Some(8));
        assert!(repo.try_reserve_head("r", "sender", 11).await.unwrap());
        assert_eq!(repo.get("r", "sender").await.unwrap(), Some(12));
        assert!(repo
            .try_reserve_head("r", "sender", u64::MAX)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_in_memory_repository_creation() {
        let repo = TransactionCounterRepositoryStorage::new_in_memory();

        matches!(repo, TransactionCounterRepositoryStorage::InMemory(_));
    }

    #[tokio::test]
    async fn test_enum_wrapper_delegation() {
        let repo = TransactionCounterRepositoryStorage::new_in_memory();

        // Test that the enum wrapper properly delegates to the underlying implementation
        let result = repo.get("test_relayer", "0x1234").await.unwrap();
        assert_eq!(result, None);

        repo.set("test_relayer", "0x1234", 100).await.unwrap();
        let result = repo.get("test_relayer", "0x1234").await.unwrap();
        assert_eq!(result, Some(100));

        let current = repo
            .get_and_increment("test_relayer", "0x1234")
            .await
            .unwrap();
        assert_eq!(current, 100);

        let result = repo.get("test_relayer", "0x1234").await.unwrap();
        assert_eq!(result, Some(101));

        let new_value = repo.decrement("test_relayer", "0x1234").await.unwrap();
        assert_eq!(new_value, 100);
    }

    #[tokio::test]
    async fn test_enum_wrapper_drop_all_entries() {
        let repo = TransactionCounterRepositoryStorage::new_in_memory();

        repo.set("relayer_1", "0x1234", 100).await.unwrap();
        repo.set("relayer_2", "0x5678", 200).await.unwrap();

        repo.drop_all_entries().await.unwrap();

        assert_eq!(repo.get("relayer_1", "0x1234").await.unwrap(), None);
        assert_eq!(repo.get("relayer_2", "0x5678").await.unwrap(), None);
    }
}
