//! This module provides an in-memory implementation of a transaction counter.
//!
//! The `InMemoryTransactionCounter` struct is used to track and manage transaction nonces
//! for different relayers and addresses. It supports operations to get, increment, decrement,
//! and set nonce values. This implementation uses a `DashMap` for concurrent access and
//! modification of the nonce values.
use async_trait::async_trait;
use dashmap::DashMap;

use crate::repositories::{RepositoryError, TransactionCounterTrait};

#[derive(Debug, Default, Clone)]
pub struct InMemoryTransactionCounter {
    store: DashMap<(String, String), u64>, // (relayer_id, address) -> nonce/sequence
}

impl InMemoryTransactionCounter {
    pub fn new() -> Self {
        Self {
            store: DashMap::new(),
        }
    }
}

#[async_trait]
impl TransactionCounterTrait for InMemoryTransactionCounter {
    async fn get(&self, relayer_id: &str, address: &str) -> Result<Option<u64>, RepositoryError> {
        Ok(self
            .store
            .get(&(relayer_id.to_string(), address.to_string()))
            .map(|n| *n))
    }

    async fn try_reserve_head(
        &self,
        relayer_id: &str,
        address: &str,
        head: u64,
    ) -> Result<bool, RepositoryError> {
        let next = head
            .checked_add(1)
            .ok_or_else(|| RepositoryError::InvalidData("Nonce overflow".into()))?;
        let mut slot = self
            .store
            .entry((relayer_id.to_owned(), address.to_owned()))
            .or_insert(head);
        if *slot > head {
            return Ok(false);
        }
        *slot = next;
        Ok(true)
    }

    async fn get_and_increment(
        &self,
        relayer_id: &str,
        address: &str,
    ) -> Result<u64, RepositoryError> {
        let mut entry = self
            .store
            .entry((relayer_id.to_string(), address.to_string()))
            .or_insert(0);
        let current = *entry;
        *entry += 1;
        Ok(current)
    }

    async fn decrement(&self, relayer_id: &str, address: &str) -> Result<u64, RepositoryError> {
        let mut entry = self
            .store
            .get_mut(&(relayer_id.to_string(), address.to_string()))
            .ok_or_else(|| RepositoryError::NotFound(format!("Counter not found for {address}")))?;
        if *entry > 0 {
            *entry -= 1;
        }
        Ok(*entry)
    }

    async fn set(
        &self,
        relayer_id: &str,
        address: &str,
        value: u64,
    ) -> Result<(), RepositoryError> {
        self.store
            .insert((relayer_id.to_string(), address.to_string()), value);
        Ok(())
    }

    async fn sync_floor(
        &self,
        relayer_id: &str,
        address: &str,
        floor: u64,
    ) -> Result<u64, RepositoryError> {
        // Hold the shard entry lock across read-compare-write so the monotonic max is atomic
        // with respect to concurrent `sync_floor`/`set` on the same key.
        let mut entry = self
            .store
            .entry((relayer_id.to_string(), address.to_string()))
            .or_insert(floor);
        if *entry < floor {
            *entry = floor;
        }
        Ok(*entry)
    }

    async fn set_if_equals(
        &self,
        relayer_id: &str,
        address: &str,
        expected: u64,
        value: u64,
    ) -> Result<bool, RepositoryError> {
        // Hold the shard entry lock across read-compare-write so the compare-and-set is atomic
        // with respect to concurrent `sync_floor`/`set`/`get_and_increment` on the same key.
        // Never inserts: a missing key is a no-op that returns `false`.
        match self
            .store
            .get_mut(&(relayer_id.to_string(), address.to_string()))
        {
            Some(mut entry) if *entry == expected && value < expected => {
                *entry = value;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn drop_all_entries(&self) -> Result<(), RepositoryError> {
        self.store.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_decrement_not_found() {
        let store = InMemoryTransactionCounter::new();
        let result = store.decrement("nonexistent", "0x1234").await;
        assert!(matches!(result, Err(RepositoryError::NotFound(_))));
    }

    #[tokio::test]
    async fn test_nonce_store() {
        let store = InMemoryTransactionCounter::new();
        let relayer_id = "relayer_1";
        let address = "0x1234";

        // Initially should be None
        assert_eq!(store.get(relayer_id, address).await.unwrap(), None);

        // Set a value explicitly
        store.set(relayer_id, address, 100).await.unwrap();
        assert_eq!(store.get(relayer_id, address).await.unwrap(), Some(100));

        // Increment
        assert_eq!(
            store.get_and_increment(relayer_id, address).await.unwrap(),
            100
        );
        assert_eq!(store.get(relayer_id, address).await.unwrap(), Some(101));

        // Decrement
        assert_eq!(store.decrement(relayer_id, address).await.unwrap(), 100);
        assert_eq!(store.get(relayer_id, address).await.unwrap(), Some(100));
    }

    #[tokio::test]
    async fn test_sync_floor_no_rewind() {
        let store = InMemoryTransactionCounter::new();
        let (relayer, address) = ("relayer_1", "0xabc");

        // Counter starts at sequence S = 5 (next to allocate).
        store.set(relayer, address, 5).await.unwrap();
        // Concurrent allocations advance it 10 ahead -> 15.
        for _ in 0..10 {
            store.get_and_increment(relayer, address).await.unwrap();
        }
        assert_eq!(store.get(relayer, address).await.unwrap(), Some(15));

        // Recovery observes the stale chain floor (S+1 = 6); it MUST NOT rewind below 15.
        let effective = store.sync_floor(relayer, address, 6).await.unwrap();
        assert_eq!(effective, 15);
        assert_eq!(store.get(relayer, address).await.unwrap(), Some(15));

        // But it DOES advance when the chain floor is genuinely ahead.
        let effective = store.sync_floor(relayer, address, 20).await.unwrap();
        assert_eq!(effective, 20);
        assert_eq!(store.get(relayer, address).await.unwrap(), Some(20));
    }

    #[tokio::test]
    async fn test_sync_floor_seeds_when_unset() {
        let store = InMemoryTransactionCounter::new();
        let effective = store.sync_floor("relayer_1", "0xabc", 7).await.unwrap();
        assert_eq!(effective, 7);
        assert_eq!(store.get("relayer_1", "0xabc").await.unwrap(), Some(7));
    }

    #[tokio::test]
    async fn test_set_if_equals_applies_when_expected_matches_and_value_is_lower() {
        let store = InMemoryTransactionCounter::new();
        let (relayer, address) = ("relayer_1", "0xabc");

        store.set(relayer, address, 15).await.unwrap();

        let applied = store.set_if_equals(relayer, address, 15, 5).await.unwrap();
        assert!(applied);
        assert_eq!(store.get(relayer, address).await.unwrap(), Some(5));
    }

    #[tokio::test]
    async fn test_set_if_equals_returns_false_when_current_does_not_match_expected() {
        let store = InMemoryTransactionCounter::new();
        let (relayer, address) = ("relayer_1", "0xabc");

        store.set(relayer, address, 20).await.unwrap();

        let applied = store.set_if_equals(relayer, address, 15, 5).await.unwrap();
        assert!(!applied);
        assert_eq!(store.get(relayer, address).await.unwrap(), Some(20));
    }

    #[tokio::test]
    async fn test_set_if_equals_returns_false_on_missing_key() {
        let store = InMemoryTransactionCounter::new();
        let (relayer, address) = ("relayer_1", "0xabc");

        let applied = store.set_if_equals(relayer, address, 15, 5).await.unwrap();
        assert!(!applied);
        assert_eq!(store.get(relayer, address).await.unwrap(), None);
    }

    #[tokio::test]
    async fn test_set_if_equals_returns_false_when_value_not_lower() {
        let store = InMemoryTransactionCounter::new();
        let (relayer, address) = ("relayer_1", "0xabc");

        store.set(relayer, address, 15).await.unwrap();

        let applied = store.set_if_equals(relayer, address, 15, 15).await.unwrap();
        assert!(!applied);
        assert_eq!(store.get(relayer, address).await.unwrap(), Some(15));
    }

    #[tokio::test]
    async fn test_drop_all_entries() {
        let store = InMemoryTransactionCounter::new();

        store.set("relayer_1", "0x1234", 100).await.unwrap();
        store.set("relayer_1", "0x5678", 200).await.unwrap();
        store.set("relayer_2", "0x1234", 300).await.unwrap();

        assert_eq!(store.get("relayer_1", "0x1234").await.unwrap(), Some(100));

        store.drop_all_entries().await.unwrap();

        assert_eq!(store.get("relayer_1", "0x1234").await.unwrap(), None);
        assert_eq!(store.get("relayer_1", "0x5678").await.unwrap(), None);
        assert_eq!(store.get("relayer_2", "0x1234").await.unwrap(), None);
    }

    #[tokio::test]
    async fn test_multiple_relayers() {
        let store = InMemoryTransactionCounter::new();

        // Setup different relayer/address combinations
        store.set("relayer_1", "0x1234", 100).await.unwrap();
        store.set("relayer_1", "0x5678", 200).await.unwrap();
        store.set("relayer_2", "0x1234", 300).await.unwrap();

        // Verify independent counters
        assert_eq!(store.get("relayer_1", "0x1234").await.unwrap(), Some(100));
        assert_eq!(store.get("relayer_1", "0x5678").await.unwrap(), Some(200));
        assert_eq!(store.get("relayer_2", "0x1234").await.unwrap(), Some(300));

        // Verify independent increments
        assert_eq!(
            store
                .get_and_increment("relayer_1", "0x1234")
                .await
                .unwrap(),
            100
        );
        assert_eq!(
            store
                .get_and_increment("relayer_1", "0x1234")
                .await
                .unwrap(),
            101
        );
        assert_eq!(
            store
                .get_and_increment("relayer_1", "0x5678")
                .await
                .unwrap(),
            200
        );
        assert_eq!(
            store
                .get_and_increment("relayer_1", "0x5678")
                .await
                .unwrap(),
            201
        );
        assert_eq!(store.get("relayer_2", "0x1234").await.unwrap(), Some(300));
    }
}
