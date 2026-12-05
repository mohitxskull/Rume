//! Redis-backed [`PubSub`] implementation.

use std::fmt::Debug;

use futures_util::StreamExt;
use rume_data::redis::RedisPool;

use crate::pubsub::{BoxFuture, PubSub, PubSubError, PubSubMessage, PubSubSubscription};

/// Redis [`PubSub`] backend using `PUBLISH` and `SUBSCRIBE`.
#[derive(Clone)]
pub struct RedisPubSub {
    pool: RedisPool,
    // Why: `deadpool_redis::Manager` keeps its `redis::Client` private and hands out
    // `MultiplexedConnection`s, which cannot enter `SUBSCRIBE` mode; `from_url` / `with_client`
    // retain a `redis::Client` so `subscribe()` can open a dedicated `redis::aio::PubSub`.
    client: Option<redis::Client>,
}

impl Debug for RedisPubSub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisPubSub")
            .field("has_client", &self.client.is_some())
            .finish_non_exhaustive()
    }
}

impl RedisPubSub {
    /// Creates a new [`RedisPubSub`] from a [`RedisPool`] (supports `publish` only).
    pub fn new(pool: RedisPool) -> Self {
        Self { pool, client: None }
    }

    /// Creates a new [`RedisPubSub`] with both a [`RedisPool`] and a `redis::Client`
    /// for dedicated `SUBSCRIBE` connections.
    pub fn with_client(pool: RedisPool, client: redis::Client) -> Self {
        Self {
            pool,
            client: Some(client),
        }
    }

    /// Creates a new [`RedisPubSub`] from a Redis connection URL (supports both `publish` and `subscribe`).
    pub fn from_url(url: &str) -> Result<Self, PubSubError> {
        let pool = RedisPool::from_url(url)
            .map_err(|e| PubSubError::Transport(format!("failed to create redis pool: {e}")))?;
        let client = redis::Client::open(url)
            .map_err(|e| PubSubError::Transport(format!("failed to open redis client: {e}")))?;
        Ok(Self {
            pool,
            client: Some(client),
        })
    }

    /// Returns a reference to the underlying Redis pool.
    pub fn pool(&self) -> &RedisPool {
        &self.pool
    }
}

struct RedisSubscription {
    stream: redis::aio::PubSubStream,
}

impl Debug for RedisSubscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisSubscription").finish_non_exhaustive()
    }
}

impl PubSubSubscription for RedisSubscription {
    fn recv(&mut self) -> BoxFuture<'_, Result<Option<PubSubMessage>, PubSubError>> {
        Box::pin(async move {
            match self.stream.next().await {
                Some(msg) => Ok(Some(PubSubMessage {
                    topic: msg.get_channel_name().to_string(),
                    payload: msg.get_payload_bytes().to_vec(),
                })),
                // Why: the stream only ends when the TCP connection to Redis
                // dropped; reporting a clean close would make the distributed
                // bridge exit permanently instead of reconnecting.
                None => Err(PubSubError::Transport(
                    "redis pubsub stream disconnected".to_string(),
                )),
            }
        })
    }
}

impl PubSub for RedisPubSub {
    fn publish<'a>(
        &'a self,
        topic: &'a str,
        payload: &'a [u8],
    ) -> BoxFuture<'a, Result<(), PubSubError>> {
        Box::pin(async move {
            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|e| PubSubError::Transport(format!("redis pool get failed: {e}")))?;
            redis::cmd("PUBLISH")
                .arg(topic)
                .arg(payload)
                .query_async::<i64>(&mut *conn)
                .await
                .map_err(|e| PubSubError::Transport(format!("redis PUBLISH failed: {e}")))?;
            Ok(())
        })
    }

    fn subscribe<'a>(
        &'a self,
        topic: &'a str,
    ) -> BoxFuture<'a, Result<Box<dyn PubSubSubscription>, PubSubError>> {
        Box::pin(async move {
            let client = self.client.as_ref().ok_or_else(|| {
                PubSubError::Transport(
                    "RedisPubSub::subscribe requires a redis::Client; construct via RedisPubSub::from_url or RedisPubSub::with_client".into(),
                )
            })?;
            let mut pubsub = client.get_async_pubsub().await.map_err(|e| {
                PubSubError::Transport(format!("redis get_async_pubsub failed: {e}"))
            })?;
            pubsub
                .subscribe(topic)
                .await
                .map_err(|e| PubSubError::Transport(format!("redis SUBSCRIBE failed: {e}")))?;
            Ok(Box::new(RedisSubscription {
                stream: pubsub.into_on_message(),
            }) as Box<dyn PubSubSubscription>)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Pulls complete RESP arrays (`*N` with `N` bulk strings) out of `buf`.
    fn take_commands(buf: &mut Vec<u8>) -> Vec<Vec<String>> {
        let mut commands = Vec::new();
        loop {
            let Some(header_end) = buf.windows(2).position(|w| w == b"\r\n") else {
                return commands;
            };
            let Ok(count) = std::str::from_utf8(&buf[1..header_end])
                .ok()
                .and_then(|n| n.parse::<usize>().ok())
                .ok_or(())
            else {
                return commands;
            };
            let mut cursor = header_end + 2;
            let mut args = Vec::with_capacity(count);
            for _ in 0..count {
                let Some(len_end) = buf[cursor..]
                    .windows(2)
                    .position(|w| w == b"\r\n")
                    .map(|pos| cursor + pos)
                else {
                    return commands;
                };
                let Ok(len) = std::str::from_utf8(&buf[cursor + 1..len_end])
                    .ok()
                    .and_then(|n| n.parse::<usize>().ok())
                    .ok_or(())
                else {
                    return commands;
                };
                let start = len_end + 2;
                let end = start + len;
                if buf.len() < end + 2 {
                    return commands;
                }
                args.push(String::from_utf8_lossy(&buf[start..end]).to_string());
                cursor = end + 2;
            }
            buf.drain(..cursor);
            commands.push(args);
        }
    }

    #[tokio::test]
    async fn eof_on_the_redis_socket_is_a_transport_error_not_a_clean_close() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake redis");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut pending = Vec::new();
            let mut buf = [0u8; 1024];
            loop {
                let n = socket.read(&mut buf).await.expect("read");
                if n == 0 {
                    return;
                }
                pending.extend_from_slice(&buf[..n]);
                for command in take_commands(&mut pending) {
                    let verb = command.first().map(|arg| arg.to_ascii_uppercase());
                    match verb.as_deref() {
                        Some("SUBSCRIBE") | Some("UNSUBSCRIBE") => {
                            let kind = verb.as_deref().unwrap().to_ascii_lowercase();
                            let channel = command.get(1).cloned().unwrap_or_default();
                            let reply = format!(
                                "*3\r\n${}\r\n{}\r\n${}\r\n{}\r\n:1\r\n",
                                kind.len(),
                                kind,
                                channel.len(),
                                channel
                            );
                            socket.write_all(reply.as_bytes()).await.expect("confirm");
                            // Drop the socket: what a Redis restart/failover looks like.
                            return;
                        }
                        _ => socket.write_all(b"+OK\r\n").await.expect("reply"),
                    }
                }
            }
        });

        let pubsub = RedisPubSub::from_url(&format!("redis://{addr}")).expect("pubsub");
        // Why the timeouts: a hanging fake server used to wedge the whole test
        // binary forever; a bounded failure is always better than a deadlock.
        let mut sub = tokio::time::timeout(Duration::from_secs(10), pubsub.subscribe("topic"))
            .await
            .expect("subscribe must not hang")
            .expect("subscribe");
        let err = tokio::time::timeout(Duration::from_secs(10), sub.recv())
            .await
            .expect("recv must not hang on a dropped connection")
            .expect_err("a dropped connection must not look like a clean close");
        assert!(matches!(err, PubSubError::Transport(_)), "{err:?}");
    }
}
