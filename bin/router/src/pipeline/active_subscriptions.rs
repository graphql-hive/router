use std::sync::Arc;

use crate::executor::execution::plan::SubscriptionFailure;
use crate::executor::executors::graphql_transport_ws::RetryableClose;
use crate::executor::response::graphql_error::GraphQLError;
use crate::telemetry::logging::targets;
use bytes::Bytes;
use dashmap::DashMap;
use tokio::sync::broadcast;
use tracing::trace;
use ulid::Ulid;

use crate::shared_state::SharedRouterResponseGuard;

pub type SubscriptionId = String;

#[derive(Clone, Debug)]
pub enum SubscriptionEvent {
    /// A normal subscription event from the upstream, already serialized.
    /// Uses Bytes for zero-copy cloning across broadcast receivers.
    Raw(Bytes),
    /// An error pushed externally (e.g. supergraph reload, shutdown).
    /// Consumers should yield this as the final event and then stop.
    Error(Vec<GraphQLError>),
    /// The upstream failed, already serialized. The last event of the subscription.
    Failed {
        payload: Bytes,
        retryable_close: Option<RetryableClose>,
    },
}

impl From<Result<Vec<u8>, SubscriptionFailure>> for SubscriptionEvent {
    fn from(chunk: Result<Vec<u8>, SubscriptionFailure>) -> Self {
        match chunk {
            Ok(data) => Self::Raw(data.into()),
            Err(failure) => Self::Failed {
                payload: failure.payload.into(),
                retryable_close: failure.retryable_close,
            },
        }
    }
}

#[derive(Clone)]
pub struct ActiveSubscriptions {
    map: Arc<DashMap<SubscriptionId, broadcast::Sender<SubscriptionEvent>>>,
    broadcast_capacity: usize,
}

impl ActiveSubscriptions {
    pub fn new(broadcast_capacity: usize) -> Self {
        Self {
            map: Arc::new(DashMap::new()),
            broadcast_capacity,
        }
    }

    /// Register a new active subscription. Returns a producer handle for the upstream pump
    /// and a pre-subscribed receiver for the leader consumer. The pump task owns the handle
    /// for the full lifetime of the upstream stream - when the handle drops (pump done or all
    /// receivers gone) the broadcast channel closes and all consumer receivers terminate.
    pub fn register(
        &self,
        guard: Option<SharedRouterResponseGuard>,
    ) -> (ProducerHandle, broadcast::Receiver<SubscriptionEvent>) {
        let (sender, receiver) = broadcast::channel(self.broadcast_capacity);
        let id = Ulid::generate().to_string();
        self.map.insert(id.clone(), sender.clone());

        let handle = ProducerHandle {
            id: id.clone(),
            map: self.map.clone(),
            sender,
            _guard: guard,
        };

        trace!(target: targets::SUBSCRIPTIONS, subscription_id = %id, "registered new subscription");

        (handle, receiver)
    }

    /// Close all active subscriptions with an error and clear the registry.
    pub fn close_all_with_error(&self, errors: Vec<GraphQLError>) {
        let item = SubscriptionEvent::Error(errors);
        for entry in self.map.iter() {
            let _ = entry.send(item.clone());
        }
        self.map.clear();
    }
}

/// Held by the upstream pump task for the full lifetime of the stream. Dropping it removes
/// the subscription from the registry, closes the broadcast channel, and drops the inflight
/// cleanup guard - which removes the dedupe entry so new requests start a fresh upstream.
pub struct ProducerHandle {
    id: SubscriptionId,
    map: Arc<DashMap<SubscriptionId, broadcast::Sender<SubscriptionEvent>>>,
    sender: broadcast::Sender<SubscriptionEvent>,
    _guard: Option<SharedRouterResponseGuard>,
}

impl ProducerHandle {
    pub fn sender(&self) -> &broadcast::Sender<SubscriptionEvent> {
        &self.sender
    }

    /// Returns false when all consumers have gone and the event cannot be delivered.
    pub fn send(&self, item: SubscriptionEvent) -> bool {
        self.sender.send(item).is_ok()
    }
}

impl Drop for ProducerHandle {
    fn drop(&mut self) {
        self.map.remove(&self.id);
        trace!(target: targets::SUBSCRIPTIONS, subscription_id = %self.id, "producer dropped, upstream closed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_chunk_keeps_its_retryable_close() {
        let event = SubscriptionEvent::from(Err(SubscriptionFailure {
            payload: b"failure".to_vec(),
            retryable_close: Some(RetryableClose::GoingAway),
        }));
        let SubscriptionEvent::Failed {
            payload,
            retryable_close,
        } = event
        else {
            panic!("expected a failed event, got {event:?}");
        };
        assert_eq!(payload, Bytes::from_static(b"failure"));
        assert_eq!(retryable_close, Some(RetryableClose::GoingAway));
    }

    #[test]
    fn an_event_chunk_is_raw() {
        let event = SubscriptionEvent::from(Ok(b"event".to_vec()));
        assert!(matches!(event, SubscriptionEvent::Raw(data) if data == "event"));
    }
}
