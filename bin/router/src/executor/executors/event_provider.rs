use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use dashmap::DashMap;
use futures::{
    stream::{self, BoxStream, SelectAll},
    StreamExt,
};
use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;

/// A client-visible failure. Never include channel names or message contents.
#[derive(Debug, thiserror::Error)]
#[error("Event provider failed: {0}")]
pub struct EventProviderError(pub String);

/// The router calls `subscribe` once per client subscription with all rendered channels.
/// Providers should multiplex subscribers to the same channel. Dropping the returned
/// stream unsubscribes that subscriber. Delivery is best effort: skip messages lost to
/// lag and reserve errors for failures that terminate the subscription. The router
/// also drops incoming messages when its downstream subscription buffer is full.
#[async_trait]
pub trait EventProvider: Send + Sync {
    /// Subscribes to all channels and delivers their raw messages in a single stream.
    async fn subscribe(
        &self,
        channels: &[String],
    ) -> Result<BoxStream<'static, Result<Bytes, EventProviderError>>, EventProviderError>;
}

#[derive(Default, Clone)]
pub(super) struct MemoryProvider {
    senders: Arc<DashMap<String, broadcast::Sender<Bytes>>>,
}

impl MemoryProvider {
    #[cfg(any(test, feature = "testing"))]
    pub(super) fn publish(&self, channel: &str, message: Bytes) -> bool {
        self.senders
            .get(channel)
            .is_some_and(|tx| tx.send(message).is_ok())
    }
}

struct MemorySubscription {
    provider: MemoryProvider,
    channels: Vec<String>,
    receivers: SelectAll<BroadcastStream<Bytes>>,
}

impl Drop for MemorySubscription {
    fn drop(&mut self) {
        self.receivers.clear();
        for channel in &self.channels {
            self.provider
                .senders
                .remove_if(channel, |_, tx| tx.receiver_count() == 0);
        }
    }
}

#[async_trait]
impl EventProvider for MemoryProvider {
    async fn subscribe(
        &self,
        channels: &[String],
    ) -> Result<BoxStream<'static, Result<Bytes, EventProviderError>>, EventProviderError> {
        let receivers = stream::select_all(channels.iter().map(|channel| {
            let sender = self
                .senders
                .entry(channel.clone())
                .or_insert_with(|| broadcast::channel(128).0);
            BroadcastStream::new(sender.subscribe())
        }));
        let mut subscription = MemorySubscription {
            provider: self.clone(),
            channels: channels.to_vec(),
            receivers,
        };
        Ok(Box::pin(async_stream::stream! {
            while let Some(message) = subscription.receivers.next().await {
                if let Ok(bytes) = message {
                    yield Ok(bytes);
                }
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn skips_lagged_messages_without_unsubscribing() {
        let bus = MemoryProvider::default();
        let mut stream = bus.subscribe(&["a".into()]).await.unwrap();
        for id in 0..129 {
            assert!(bus.publish("a", id.to_string().into()));
        }
        assert_eq!(stream.next().await.unwrap().unwrap(), "1");
    }

    #[tokio::test]
    async fn merges_channels_until_the_last_subscriber_leaves() {
        let bus = MemoryProvider::default();
        let mut first = bus.subscribe(&["a".into(), "b".into()]).await.unwrap();
        let mut second = bus.subscribe(&["b".into()]).await.unwrap();
        assert!(bus.publish("a", "one".into()));
        assert_eq!(first.next().await.unwrap().unwrap(), "one");
        assert!(bus.publish("b", "two".into()));
        assert_eq!(first.next().await.unwrap().unwrap(), "two");
        drop(first);
        assert_eq!(second.next().await.unwrap().unwrap(), "two");
        assert_eq!(bus.senders.len(), 1);
        drop(second);
        assert!(bus.senders.is_empty());
    }
}
