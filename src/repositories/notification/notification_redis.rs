//! Redis-backed implementation of the NotificationRepository.

use crate::models::{NotificationRepoModel, PaginationQuery, RepositoryError};
use crate::repositories::redis_base::RedisRepository;
use crate::repositories::{BatchRetrievalResult, PaginatedResult, Repository};
use crate::utils::{EncryptionContext, RedisConnections};
use async_trait::async_trait;
use redis::AsyncCommands;
use std::fmt;
use std::sync::Arc;
use tracing::{debug, error, warn};

const NOTIFICATION_PREFIX: &str = "notification";
const NOTIFICATION_LIST_KEY: &str = "notification_list";

#[derive(Clone)]
pub struct RedisNotificationRepository {
    pub connections: Arc<RedisConnections>,
    pub key_prefix: String,
}

impl RedisRepository for RedisNotificationRepository {}

impl RedisNotificationRepository {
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

    /// Generate key for notification data: notification:{notification_id}
    fn notification_key(&self, notification_id: &str) -> String {
        format!(
            "{}:{}:{}",
            self.key_prefix, NOTIFICATION_PREFIX, notification_id
        )
    }

    /// Generate key for notification list: notification_list (set of all notification IDs)
    fn notification_list_key(&self) -> String {
        format!("{}:{}", self.key_prefix, NOTIFICATION_LIST_KEY)
    }

    /// Batch fetch notifications by IDs
    async fn get_notifications_by_ids(
        &self,
        ids: &[String],
    ) -> Result<BatchRetrievalResult<NotificationRepoModel>, RepositoryError> {
        if ids.is_empty() {
            debug!("no notification IDs provided for batch fetch");
            return Ok(BatchRetrievalResult {
                results: vec![],
                failed_ids: vec![],
            });
        }

        let mut conn = self
            .get_connection(self.connections.reader(), "get_by_ids")
            .await?;
        let keys: Vec<String> = ids.iter().map(|id| self.notification_key(id)).collect();

        debug!(count = %keys.len(), "batch fetching notification data");

        let values: Vec<Option<String>> = conn
            .mget(&keys)
            .await
            .map_err(|e| self.map_redis_error(e, "batch_fetch_notifications"))?;

        let mut notifications = Vec::new();
        let mut failed_count = 0;
        let mut failed_ids = Vec::new();
        for (i, value) in values.into_iter().enumerate() {
            match value {
                Some(json) => {
                    // Deserialize with AAD context (decryption bound to storage key)
                    let key = keys[i].clone();
                    match EncryptionContext::with_aad_sync(key, || {
                        self.deserialize_entity::<NotificationRepoModel>(
                            &json,
                            &ids[i],
                            "notification",
                        )
                    }) {
                        Ok(notification) => notifications.push(notification),
                        Err(e) => {
                            failed_count += 1;
                            error!(error = %e, "failed to deserialize notification");
                            failed_ids.push(ids[i].clone());
                            // Continue processing other notifications
                        }
                    }
                }
                None => {
                    warn!("notification not found in batch fetch");
                }
            }
        }

        if failed_count > 0 {
            warn!(failed_count = %failed_count, total_count = %ids.len(), failed_ids = ?failed_ids, "failed to deserialize notifications in batch");
        }

        debug!(count = %notifications.len(), "successfully fetched notifications");
        Ok(BatchRetrievalResult {
            results: notifications,
            failed_ids,
        })
    }
}

impl fmt::Debug for RedisNotificationRepository {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedisNotificationRepository")
            .field("pool", &"<Pool>")
            .field("key_prefix", &self.key_prefix)
            .finish()
    }
}

#[async_trait]
impl Repository<NotificationRepoModel, String> for RedisNotificationRepository {
    async fn create(
        &self,
        entity: NotificationRepoModel,
    ) -> Result<NotificationRepoModel, RepositoryError> {
        if entity.id.is_empty() {
            return Err(RepositoryError::InvalidData(
                "Notification ID cannot be empty".to_string(),
            ));
        }

        if entity.url.is_empty() {
            return Err(RepositoryError::InvalidData(
                "Notification URL cannot be empty".to_string(),
            ));
        }

        let key = self.notification_key(&entity.id);
        let notification_list_key = self.notification_list_key();
        let mut conn = self
            .get_connection(self.connections.primary(), "create")
            .await?;

        debug!("creating notification");

        // Serialize notification with AAD context (encryption bound to storage key)
        let value = EncryptionContext::with_aad_sync(key.clone(), || {
            self.serialize_entity(&entity, |n| &n.id, "notification")
        })?;

        // Check if notification already exists
        let existing: Option<String> = conn
            .get(&key)
            .await
            .map_err(|e| self.map_redis_error(e, "create_notification_check"))?;

        if existing.is_some() {
            return Err(RepositoryError::ConstraintViolation(format!(
                "Notification with ID '{}' already exists",
                entity.id
            )));
        }

        // Use atomic pipeline for consistency
        let mut pipe = redis::pipe();
        pipe.atomic();
        pipe.set(&key, &value);
        pipe.sadd(&notification_list_key, &entity.id);

        pipe.exec_async(&mut conn)
            .await
            .map_err(|e| self.map_redis_error(e, "create_notification"))?;

        debug!("successfully created notification");
        Ok(entity)
    }

    async fn get_by_id(&self, id: String) -> Result<NotificationRepoModel, RepositoryError> {
        if id.is_empty() {
            return Err(RepositoryError::InvalidData(
                "Notification ID cannot be empty".to_string(),
            ));
        }

        let mut conn = self
            .get_connection(self.connections.reader(), "get_by_id")
            .await?;
        let key = self.notification_key(&id);

        debug!("fetching notification");

        let value: Option<String> = conn
            .get(&key)
            .await
            .map_err(|e| self.map_redis_error(e, "get_notification_by_id"))?;

        match value {
            Some(json) => {
                // Deserialize notification with AAD context (decryption bound to storage key)
                let notification = EncryptionContext::with_aad_sync(key, || {
                    self.deserialize_entity::<NotificationRepoModel>(&json, &id, "notification")
                })?;
                debug!("successfully fetched notification");
                Ok(notification)
            }
            None => {
                debug!("notification not found");
                Err(RepositoryError::NotFound(format!(
                    "Notification with ID '{id}' not found"
                )))
            }
        }
    }

    async fn list_all(&self) -> Result<Vec<NotificationRepoModel>, RepositoryError> {
        let notification_ids = {
            let mut conn = self
                .get_connection(self.connections.reader(), "list_all")
                .await?;
            let notification_list_key = self.notification_list_key();

            debug!("fetching all notification IDs");

            let ids: Vec<String> = conn
                .smembers(&notification_list_key)
                .await
                .map_err(|e| self.map_redis_error(e, "list_all_notification_ids"))?;

            debug!(count = %ids.len(), "found notification IDs");
            ids
            // Connection dropped here before nested call to avoid connection doubling
        };

        let notifications = self.get_notifications_by_ids(&notification_ids).await?;
        Ok(notifications.results)
    }

    async fn list_paginated(
        &self,
        query: PaginationQuery,
    ) -> Result<PaginatedResult<NotificationRepoModel>, RepositoryError> {
        if query.per_page == 0 {
            return Err(RepositoryError::InvalidData(
                "per_page must be greater than 0".to_string(),
            ));
        }

        let (total, page_ids) = {
            let mut conn = self
                .get_connection(self.connections.reader(), "list_paginated")
                .await?;
            let notification_list_key = self.notification_list_key();

            debug!(page = %query.page, per_page = %query.per_page, "fetching paginated notifications");

            let all_notification_ids: Vec<String> = conn
                .smembers(&notification_list_key)
                .await
                .map_err(|e| self.map_redis_error(e, "list_paginated_notification_ids"))?;

            let total = all_notification_ids.len() as u64;
            let start = ((query.page - 1) * query.per_page) as usize;
            let end = (start + query.per_page as usize).min(all_notification_ids.len());

            if start >= all_notification_ids.len() {
                debug!(page = %query.page, total = %total, "page is beyond available data");
                return Ok(PaginatedResult {
                    items: vec![],
                    total,
                    page: query.page,
                    per_page: query.per_page,
                });
            }

            (total, all_notification_ids[start..end].to_vec())
            // Connection dropped here before nested call to avoid connection doubling
        };

        let items = self.get_notifications_by_ids(&page_ids).await?;

        debug!(count = %items.results.len(), page = %query.page, "successfully fetched notifications for page");

        Ok(PaginatedResult {
            items: items.results.clone(),
            total,
            page: query.page,
            per_page: query.per_page,
        })
    }

    async fn update(
        &self,
        id: String,
        entity: NotificationRepoModel,
    ) -> Result<NotificationRepoModel, RepositoryError> {
        if id.is_empty() {
            return Err(RepositoryError::InvalidData(
                "Notification ID cannot be empty".to_string(),
            ));
        }

        if id != entity.id {
            return Err(RepositoryError::InvalidData(
                "Notification ID in URL does not match entity ID".to_string(),
            ));
        }

        let key = self.notification_key(&id);
        let mut conn = self
            .get_connection(self.connections.primary(), "update")
            .await?;

        debug!("updating notification");

        // Check if notification exists
        let existing: Option<String> = conn
            .get(&key)
            .await
            .map_err(|e| self.map_redis_error(e, "update_notification_check"))?;

        if existing.is_none() {
            return Err(RepositoryError::NotFound(format!(
                "Notification with ID '{id}' not found"
            )));
        }

        // Serialize notification with AAD context (encryption bound to storage key)
        let value = EncryptionContext::with_aad_sync(key.clone(), || {
            self.serialize_entity(&entity, |n| &n.id, "notification")
        })?;

        // Update notification data
        let _: () = conn
            .set(&key, value)
            .await
            .map_err(|e| self.map_redis_error(e, "update_notification"))?;

        debug!("successfully updated notification");
        Ok(entity)
    }

    async fn delete_by_id(&self, id: String) -> Result<(), RepositoryError> {
        if id.is_empty() {
            return Err(RepositoryError::InvalidData(
                "Notification ID cannot be empty".to_string(),
            ));
        }

        let key = self.notification_key(&id);
        let notification_list_key = self.notification_list_key();
        let mut conn = self
            .get_connection(self.connections.primary(), "delete_by_id")
            .await?;

        debug!("deleting notification");

        // Check if notification exists
        let existing: Option<String> = conn
            .get(&key)
            .await
            .map_err(|e| self.map_redis_error(e, "delete_notification_check"))?;

        if existing.is_none() {
            return Err(RepositoryError::NotFound(format!(
                "Notification with ID '{id}' not found"
            )));
        }

        // Use atomic pipeline to ensure consistency
        let mut pipe = redis::pipe();
        pipe.atomic();
        pipe.del(&key);
        pipe.srem(&notification_list_key, &id);

        pipe.exec_async(&mut conn)
            .await
            .map_err(|e| self.map_redis_error(e, "delete_notification"))?;

        debug!("successfully deleted notification");
        Ok(())
    }

    async fn count(&self) -> Result<usize, RepositoryError> {
        let mut conn = self
            .get_connection(self.connections.reader(), "count")
            .await?;
        let notification_list_key = self.notification_list_key();

        debug!("counting notifications");

        let count: u64 = conn
            .scard(&notification_list_key)
            .await
            .map_err(|e| self.map_redis_error(e, "count_notifications"))?;

        debug!(count = %count, "notification count");
        Ok(count as usize)
    }

    async fn has_entries(&self) -> Result<bool, RepositoryError> {
        let mut conn = self
            .get_connection(self.connections.reader(), "has_entries")
            .await?;
        let notification_list_key = self.notification_list_key();

        debug!("checking if notification entries exist");

        let exists: bool = conn
            .exists(&notification_list_key)
            .await
            .map_err(|e| self.map_redis_error(e, "has_entries_check"))?;

        debug!(exists = %exists, "notification entries exist");
        Ok(exists)
    }

    async fn drop_all_entries(&self) -> Result<(), RepositoryError> {
        let mut conn = self
            .get_connection(self.connections.primary(), "drop_all_entries")
            .await?;
        let notification_list_key = self.notification_list_key();

        debug!("dropping all notification entries");

        // Get all notification IDs first
        let notification_ids: Vec<String> = conn
            .smembers(&notification_list_key)
            .await
            .map_err(|e| self.map_redis_error(e, "drop_all_entries_get_ids"))?;

        if notification_ids.is_empty() {
            debug!("no notification entries to drop");
            return Ok(());
        }

        // Use pipeline for atomic operations
        let mut pipe = redis::pipe();
        pipe.atomic();

        // Delete all individual notification entries
        for notification_id in &notification_ids {
            let notification_key = self.notification_key(notification_id);
            pipe.del(&notification_key);
        }

        // Delete the notification list key
        pipe.del(&notification_list_key);

        pipe.exec_async(&mut conn)
            .await
            .map_err(|e| self.map_redis_error(e, "drop_all_entries_pipeline"))?;

        debug!(count = %notification_ids.len(), "dropped notification entries");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::NotificationType;
    use tokio;
    use uuid::Uuid;

    // Helper function to create test notifications
    fn create_test_notification(id: &str) -> NotificationRepoModel {
        NotificationRepoModel {
            id: id.to_string(),
            notification_type: NotificationType::Webhook,
            url: "http://localhost:8080/webhook".to_string(),
            signing_key: None,
        }
    }

    fn create_test_notification_with_url(id: &str, url: &str) -> NotificationRepoModel {
        NotificationRepoModel {
            id: id.to_string(),
            notification_type: NotificationType::Webhook,
            url: url.to_string(),
            signing_key: None,
        }
    }

    async fn setup_test_repo() -> RedisNotificationRepository {
        setup_test_repo_with_pool_size(16).await
    }

    async fn setup_test_repo_with_pool_size(pool_size: usize) -> RedisNotificationRepository {
        // Use a mock Redis URL - in real integration tests, this would connect to a test Redis instance
        let redis_url = std::env::var("REDIS_TEST_URL")
            .or_else(|_| std::env::var("REDIS_URL"))
            .unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());

        let cfg = deadpool_redis::Config::from_url(&redis_url);
        let pool = Arc::new(
            cfg.builder()
                .expect("Failed to create pool builder")
                .max_size(pool_size)
                .runtime(deadpool_redis::Runtime::Tokio1)
                .build()
                .expect("Failed to build Redis pool"),
        );
        let connections = Arc::new(RedisConnections::new_single_pool(pool));

        let random_id = uuid::Uuid::new_v4().to_string();
        let key_prefix = format!("test_prefix:{random_id}");

        RedisNotificationRepository::new(connections, key_prefix)
            .expect("Failed to create RedisNotificationRepository")
    }

    /// Runs `$call` with a timeout. With a pool of one connection, a method that holds its
    /// connection while asking for a second one waits forever, so a timeout means the method
    /// nests pool acquisitions.
    macro_rules! single_conn {
        ($name:literal, $call:expr) => {
            tokio::time::timeout(std::time::Duration::from_secs(5), $call)
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "{} waited for a second pool connection (nested acquisition)",
                        $name
                    )
                })
        };
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_methods_work_with_single_connection_pool() {
        let repo = setup_test_repo_with_pool_size(1).await;
        let id = Uuid::new_v4().to_string();
        let query = || PaginationQuery {
            page: 1,
            per_page: 10,
        };

        single_conn!("create", repo.create(create_test_notification(&id))).unwrap();
        single_conn!("get_by_id", repo.get_by_id(id.clone())).unwrap();
        single_conn!("list_all", repo.list_all()).unwrap();
        single_conn!("list_paginated", repo.list_paginated(query())).unwrap();
        single_conn!("count", repo.count()).unwrap();
        single_conn!("has_entries", repo.has_entries()).unwrap();
        single_conn!(
            "update",
            repo.update(
                id.clone(),
                create_test_notification_with_url(&id, "http://localhost:9090/webhook")
            )
        )
        .unwrap();
        single_conn!("delete_by_id", repo.delete_by_id(id.clone())).unwrap();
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
        let redis_url = std::env::var("REDIS_TEST_URL")
            .unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
        let cfg = deadpool_redis::Config::from_url(&redis_url);
        let pool = Arc::new(
            cfg.builder()
                .expect("Failed to create pool builder")
                .max_size(16)
                .runtime(deadpool_redis::Runtime::Tokio1)
                .build()
                .expect("Failed to build Redis pool"),
        );
        let connections = Arc::new(RedisConnections::new_single_pool(pool));

        let result = RedisNotificationRepository::new(connections, "".to_string());
        assert!(matches!(result, Err(RepositoryError::InvalidData(_))));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_key_generation() {
        let repo = setup_test_repo().await;

        let notification_key = repo.notification_key("test-id");
        assert!(notification_key.contains(":notification:test-id"));

        let list_key = repo.notification_list_key();
        assert!(list_key.contains(":notification_list"));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_serialize_deserialize_notification() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let notification = create_test_notification(&random_id);
        let test_key = format!("test_prefix:notification:{random_id}");

        let serialized = EncryptionContext::with_aad_sync(test_key.clone(), || {
            repo.serialize_entity(&notification, |n| &n.id, "notification")
        })
        .expect("Serialization should succeed");

        let deserialized: NotificationRepoModel =
            EncryptionContext::with_aad_sync(test_key, || {
                repo.deserialize_entity(&serialized, &random_id, "notification")
            })
            .expect("Deserialization should succeed");

        assert_eq!(notification.id, deserialized.id);
        assert_eq!(
            notification.notification_type,
            deserialized.notification_type
        );
        assert_eq!(notification.url, deserialized.url);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_create_notification() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let notification = create_test_notification(&random_id);

        let result = repo.create(notification.clone()).await.unwrap();
        assert_eq!(result.id, notification.id);
        assert_eq!(result.url, notification.url);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_get_notification() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let notification = create_test_notification(&random_id);

        repo.create(notification.clone()).await.unwrap();
        let stored = repo.get_by_id(random_id.to_string()).await.unwrap();
        assert_eq!(stored.id, notification.id);
        assert_eq!(stored.url, notification.url);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_list_all_notifications() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let random_id2 = Uuid::new_v4().to_string();

        let notification1 = create_test_notification(&random_id);
        let notification2 = create_test_notification(&random_id2);

        repo.create(notification1).await.unwrap();
        repo.create(notification2).await.unwrap();

        let notifications = repo.list_all().await.unwrap();
        assert!(notifications.len() >= 2);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_count_notifications() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let notification = create_test_notification(&random_id);

        let count = repo.count().await.unwrap();
        repo.create(notification).await.unwrap();
        assert!(repo.count().await.unwrap() > count);
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_get_nonexistent_notification() {
        let repo = setup_test_repo().await;
        let result = repo.get_by_id("nonexistent".to_string()).await;
        assert!(matches!(result, Err(RepositoryError::NotFound(_))));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_duplicate_notification_creation() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();

        let notification = create_test_notification(&random_id);

        repo.create(notification.clone()).await.unwrap();
        let result = repo.create(notification).await;

        assert!(matches!(
            result,
            Err(RepositoryError::ConstraintViolation(_))
        ));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_update_notification() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let mut notification = create_test_notification(&random_id);

        // Create the notification first
        repo.create(notification.clone()).await.unwrap();

        // Update the notification
        notification.url = "http://updated.example.com/webhook".to_string();
        let result = repo
            .update(random_id.to_string(), notification.clone())
            .await
            .unwrap();
        assert_eq!(result.url, "http://updated.example.com/webhook");

        // Verify the update by fetching the notification
        let stored = repo.get_by_id(random_id.to_string()).await.unwrap();
        assert_eq!(stored.url, "http://updated.example.com/webhook");
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_delete_notification() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let notification = create_test_notification(&random_id);

        // Create the notification first
        repo.create(notification).await.unwrap();

        // Verify it exists
        let stored = repo.get_by_id(random_id.to_string()).await.unwrap();
        assert_eq!(stored.id, random_id);

        // Delete the notification
        repo.delete_by_id(random_id.to_string()).await.unwrap();

        // Verify it's gone
        let result = repo.get_by_id(random_id.to_string()).await;
        assert!(matches!(result, Err(RepositoryError::NotFound(_))));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_list_paginated() {
        let repo = setup_test_repo().await;

        // Create multiple notifications
        for i in 1..=10 {
            let random_id = Uuid::new_v4().to_string();
            let notification =
                create_test_notification_with_url(&random_id, &format!("http://test{i}.com"));
            repo.create(notification).await.unwrap();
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
    async fn test_debug_implementation() {
        let repo = setup_test_repo().await;
        let debug_str = format!("{repo:?}");
        assert!(debug_str.contains("RedisNotificationRepository"));
        assert!(debug_str.contains("test_prefix"));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_error_handling_empty_id() {
        let repo = setup_test_repo().await;

        let result = repo.get_by_id("".to_string()).await;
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
    async fn test_update_nonexistent_notification() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let notification = create_test_notification(&random_id);

        let result = repo.update(random_id.to_string(), notification).await;
        assert!(matches!(result, Err(RepositoryError::NotFound(_))));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_delete_nonexistent_notification() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();

        let result = repo.delete_by_id(random_id.to_string()).await;
        assert!(matches!(result, Err(RepositoryError::NotFound(_))));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_update_with_empty_id() {
        let repo = setup_test_repo().await;
        let notification = create_test_notification("test-id");

        let result = repo.update("".to_string(), notification).await;
        assert!(matches!(result, Err(RepositoryError::InvalidData(_))));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_delete_with_empty_id() {
        let repo = setup_test_repo().await;

        let result = repo.delete_by_id("".to_string()).await;
        assert!(matches!(result, Err(RepositoryError::InvalidData(_))));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_update_with_mismatched_id() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let notification = create_test_notification(&random_id);

        // Create the notification first
        repo.create(notification.clone()).await.unwrap();

        // Try to update with mismatched ID
        let result = repo.update("different-id".to_string(), notification).await;
        assert!(matches!(result, Err(RepositoryError::InvalidData(_))));
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_delete_maintains_list_consistency() {
        let repo = setup_test_repo().await;
        let random_id = Uuid::new_v4().to_string();
        let notification = create_test_notification(&random_id);

        // Create the notification
        repo.create(notification).await.unwrap();

        // Verify it's in the list
        let all_notifications = repo.list_all().await.unwrap();
        assert!(all_notifications.iter().any(|n| n.id == random_id));

        // Delete the notification
        repo.delete_by_id(random_id.to_string()).await.unwrap();

        // Verify it's no longer in the list
        let all_notifications = repo.list_all().await.unwrap();
        assert!(!all_notifications.iter().any(|n| n.id == random_id));
    }

    // test has_entries
    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_has_entries() {
        let repo = setup_test_repo().await;
        assert!(!repo.has_entries().await.unwrap());

        let notification = create_test_notification("test");
        repo.create(notification.clone()).await.unwrap();
        assert!(repo.has_entries().await.unwrap());
    }

    #[tokio::test]
    #[ignore = "Requires active Redis instance"]
    async fn test_drop_all_entries() {
        let repo = setup_test_repo().await;
        let notification = create_test_notification("test");

        repo.create(notification.clone()).await.unwrap();
        assert!(repo.has_entries().await.unwrap());

        repo.drop_all_entries().await.unwrap();
        assert!(!repo.has_entries().await.unwrap());
    }
}
