use anyhow::Result;
use async_trait::async_trait;
use debug_stub_derive::DebugStub;
use infra_utils::infra::redis::{RedisClient, RedisPool};
use prost::Message;
use proto::jobworkerp::data::{FeedDataTransport, JobId};
use std::time::Duration;

use super::{FeedPublisher, job_feed_buf_key};

/// Redis List based feed publisher for Scalable mode.
/// Publishes feed data to `job_feed_buf:{job_id}` list via RPUSH.
#[derive(Clone, DebugStub)]
pub struct RedisFeedPublisher {
    #[debug_stub = "&'static RedisClient"]
    pub redis_client: RedisClient,
    /// How long the input is kept after the last publish, so a runner that
    /// starts late (e.g. waiting for a pool slot) still receives it.
    ttl_secs: i64,
}

impl RedisFeedPublisher {
    pub fn new(redis_client: RedisClient, retention: Duration) -> Self {
        // Capped because Redis rejects an EXPIRE whose deadline overflows,
        // which would fail every publish.
        let ttl_secs = retention
            .as_secs()
            .min(crate::infra::MAX_FEED_RETENTION_SECONDS) as i64;
        Self {
            redis_client,
            ttl_secs,
        }
    }
}

#[async_trait]
impl FeedPublisher for RedisFeedPublisher {
    async fn publish_feed(&self, job_id: &JobId, data: Vec<u8>, is_final: bool) -> Result<()> {
        let buf_key = job_feed_buf_key(job_id);
        let msg = FeedDataTransport { data, is_final };
        let serialized = msg.encode_to_vec();

        let mut conn = self.redis_client.get_multiplexed_async_connection().await?;

        // MULTI/EXEC, so a dropped connection cannot leave a key without a TTL.
        redis::pipe()
            .atomic()
            .rpush(&buf_key, &serialized)
            // Refreshed on every publish, so the key only expires when no input
            // has arrived for the retention period.
            .expire(&buf_key, self.ttl_secs)
            .exec_async(&mut conn)
            .await?;

        Ok(())
    }
}

/// Deletes the Redis feed of a job; failures are only logged because the key
/// expires after the feed retention anyway.
pub async fn delete_feed(pool: &RedisPool, job_id: &JobId) {
    let result = async {
        let mut conn = pool.get().await?;
        redis::AsyncCommands::del::<_, ()>(&mut *conn, job_feed_buf_key(job_id)).await?;
        anyhow::Ok(())
    }
    .await;
    if let Err(e) = result {
        tracing::warn!("failed to delete the feed of job {}: {:?}", job_id.value, e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use infra_utils::infra::redis::new_redis_client;
    use infra_utils::infra::test::REDIS_CONFIG;
    use redis::AsyncCommands;

    fn make_publisher() -> RedisFeedPublisher {
        let client = new_redis_client(REDIS_CONFIG.clone()).unwrap();
        RedisFeedPublisher::new(client, Duration::from_secs(5))
    }

    const RETENTION_SECS: i64 = 600;

    fn publisher_with_retention() -> RedisFeedPublisher {
        let client = new_redis_client(REDIS_CONFIG.clone()).unwrap();
        RedisFeedPublisher::new(client, Duration::from_secs(RETENTION_SECS as u64))
    }

    async fn conn(publisher: &RedisFeedPublisher) -> redis::aio::MultiplexedConnection {
        publisher
            .redis_client
            .get_multiplexed_async_connection()
            .await
            .unwrap()
    }

    async fn assert_kept_for_the_retention(
        conn: &mut redis::aio::MultiplexedConnection,
        key: &str,
    ) {
        let ttl: i64 = conn.ttl(key).await.unwrap();
        assert!(
            (RETENTION_SECS - 10..=RETENTION_SECS).contains(&ttl),
            "ttl = {ttl}"
        );
    }

    async fn cleanup_key(publisher: &RedisFeedPublisher, job_id: &JobId) {
        let _: () = conn(publisher)
            .await
            .del(job_feed_buf_key(job_id))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_publish_feed_normal() {
        let publisher = make_publisher();
        let job_id = JobId { value: 900001 };
        cleanup_key(&publisher, &job_id).await;

        // Publish two messages
        publisher
            .publish_feed(&job_id, vec![1, 2, 3], false)
            .await
            .unwrap();
        publisher
            .publish_feed(&job_id, vec![4, 5], false)
            .await
            .unwrap();

        // Verify messages in Redis List
        let key = job_feed_buf_key(&job_id);
        let mut conn = publisher
            .redis_client
            .get_multiplexed_async_connection()
            .await
            .unwrap();
        let len: i64 = conn.llen(&key).await.unwrap();
        assert_eq!(len, 2);

        // LPOP and decode first message
        let raw: Vec<u8> = conn.lpop(&key, None).await.unwrap();
        let msg = FeedDataTransport::decode(raw.as_slice()).unwrap();
        assert_eq!(msg.data, vec![1, 2, 3]);
        assert!(!msg.is_final);

        // LPOP and decode second message
        let raw: Vec<u8> = conn.lpop(&key, None).await.unwrap();
        let msg = FeedDataTransport::decode(raw.as_slice()).unwrap();
        assert_eq!(msg.data, vec![4, 5]);
        assert!(!msg.is_final);

        cleanup_key(&publisher, &job_id).await;
    }

    #[tokio::test]
    async fn test_publish_feed_is_final() {
        let publisher = make_publisher();
        let job_id = JobId { value: 900002 };
        cleanup_key(&publisher, &job_id).await;

        publisher
            .publish_feed(&job_id, vec![10, 20], true)
            .await
            .unwrap();

        let key = job_feed_buf_key(&job_id);
        let mut conn = publisher
            .redis_client
            .get_multiplexed_async_connection()
            .await
            .unwrap();

        let raw: Vec<u8> = conn.lpop(&key, None).await.unwrap();
        let msg = FeedDataTransport::decode(raw.as_slice()).unwrap();
        assert_eq!(msg.data, vec![10, 20]);
        assert!(msg.is_final);

        cleanup_key(&publisher, &job_id).await;
    }

    #[tokio::test]
    async fn the_feed_is_kept_for_the_retention_period_from_the_last_publish() {
        let publisher = publisher_with_retention();
        let job_id = JobId { value: 900004 };
        let key = job_feed_buf_key(&job_id);
        cleanup_key(&publisher, &job_id).await;
        let mut conn = conn(&publisher).await;

        publisher
            .publish_feed(&job_id, vec![1], false)
            .await
            .unwrap();
        assert_kept_for_the_retention(&mut conn, &key).await;

        // Stands in for time passing since the first publish.
        let _: () = conn.expire(&key, 10).await.unwrap();
        publisher
            .publish_feed(&job_id, vec![2], false)
            .await
            .unwrap();
        assert_kept_for_the_retention(&mut conn, &key).await;

        cleanup_key(&publisher, &job_id).await;
    }

    #[tokio::test]
    async fn deleting_the_feed_removes_unconsumed_input() {
        let publisher = make_publisher();
        let job_id = JobId { value: 900005 };
        publisher
            .publish_feed(&job_id, vec![1], false)
            .await
            .unwrap();

        delete_feed(
            infra_utils::infra::test::setup_test_redis_pool().await,
            &job_id,
        )
        .await;

        let mut conn = publisher
            .redis_client
            .get_multiplexed_async_connection()
            .await
            .unwrap();
        let exists: bool = conn.exists(job_feed_buf_key(&job_id)).await.unwrap();
        assert!(!exists);
    }

    /// Unlike the Standalone store, Redis keeps no closed mark: input sent
    /// after the job ended recreates the key, which nobody reads and which
    /// expires after the retention.
    #[tokio::test]
    async fn input_published_after_the_feed_was_deleted_expires_after_the_retention() {
        let publisher = publisher_with_retention();
        let job_id = JobId { value: 900006 };
        publisher
            .publish_feed(&job_id, vec![1], false)
            .await
            .unwrap();
        delete_feed(
            infra_utils::infra::test::setup_test_redis_pool().await,
            &job_id,
        )
        .await;

        publisher
            .publish_feed(&job_id, vec![2], false)
            .await
            .unwrap();

        let mut conn = conn(&publisher).await;
        let key = job_feed_buf_key(&job_id);
        let len: i64 = conn.llen(&key).await.unwrap();
        assert_eq!(len, 1);
        assert_kept_for_the_retention(&mut conn, &key).await;

        cleanup_key(&publisher, &job_id).await;
    }

    #[tokio::test]
    async fn test_publish_feed_empty_data_final() {
        let publisher = make_publisher();
        let job_id = JobId { value: 900003 };
        cleanup_key(&publisher, &job_id).await;

        // Empty data with is_final=true (termination signal)
        publisher.publish_feed(&job_id, vec![], true).await.unwrap();

        let key = job_feed_buf_key(&job_id);
        let mut conn = publisher
            .redis_client
            .get_multiplexed_async_connection()
            .await
            .unwrap();

        let raw: Vec<u8> = conn.lpop(&key, None).await.unwrap();
        let msg = FeedDataTransport::decode(raw.as_slice()).unwrap();
        assert!(msg.data.is_empty());
        assert!(msg.is_final);

        // TTL should be set
        let ttl: i64 = conn.ttl(&key).await.unwrap();
        // Key should be expired now (no more items) but TTL was set before lpop
        // After lpop removed the only item, the key is gone
        assert!(
            ttl <= 0,
            "key should be expired after lpop removed all items"
        );

        cleanup_key(&publisher, &job_id).await;
    }
}
