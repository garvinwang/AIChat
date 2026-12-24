use redis::aio::{ConnectionManager, PubSub};

/// Create a Redis connection manager (lazy reconnect, used for commands/health).
pub async fn create_manager(redis_url: &str) -> Result<ConnectionManager, redis::RedisError> {
    let client = redis::Client::open(redis_url)?;
    client.get_connection_manager().await
}

/// Open a dedicated Pub/Sub connection (for realtime fan-out in later phases).
pub async fn open_pubsub(redis_url: &str) -> Result<PubSub, redis::RedisError> {
    let client = redis::Client::open(redis_url)?;
    client.get_async_pubsub().await
}

pub async fn ping(conn: &mut ConnectionManager) -> bool {
    match redis::cmd("PING").query_async::<String>(conn).await {
        Ok(pong) => pong == "PONG",
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use std::time::Duration;

    /// Runs only when REDIS_URL points at a reachable Redis; skips otherwise.
    #[tokio::test]
    async fn pubsub_roundtrip_when_redis_available() {
        let Ok(url) = std::env::var("REDIS_URL") else {
            return;
        };
        let Ok(mut pubsub) = open_pubsub(&url).await else {
            return;
        };
        let Ok(mut mgr) = create_manager(&url).await else {
            return;
        };
        let channel = format!("omnidesk:test:{}", uuid::Uuid::new_v4());
        pubsub.subscribe(&channel).await.expect("subscribe");

        let published: i64 = redis::cmd("PUBLISH")
            .arg(&channel)
            .arg("ping-payload")
            .query_async(&mut mgr)
            .await
            .expect("publish");
        assert_eq!(published, 1, "one subscriber should receive the message");

        let next = tokio::time::timeout(Duration::from_secs(3), pubsub.on_message().next())
            .await
            .expect("pubsub message timeout")
            .expect("pubsub stream ended");
        let payload: String = next.get_payload().expect("payload");
        assert_eq!(payload, "ping-payload");
    }
}
