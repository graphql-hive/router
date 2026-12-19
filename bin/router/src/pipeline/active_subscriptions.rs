use std::sync::Arc;

use crate::executor::execution::plan::{SubscriptionFailure, SubscriptionItem};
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
#[non_exhaustive]
pub enum SubscriptionEvent {
    /// A normal subscription event from the upstream, already serialized.
    /// Uses Bytes for zero-copy cloning across broadcast receivers.
    Raw(Bytes),
    /// An error pushed externally (e.g. supergraph reload, shutdown).
    /// Consumers should yield this as the final event and then stop.
    Error {
        errors: Vec<GraphQLError>,
        /// How to close a WebSocket client instead, when a new connection can fix the error,
        /// like after a supergraph reload. `None` when the router closes connections itself,
        /// like on shutdown.
        retryable_close: Option<RetryableClose>,
    },
    /// The upstream failed. The last event of the subscription.
    Failed(SubscriptionFailure),
}

impl From<SubscriptionItem> for SubscriptionEvent {
    fn from(item: SubscriptionItem) -> Self {
        match item {
            SubscriptionItem::Event(data) => Self::Raw(data.into()),
            SubscriptionItem::Failure(failure) => Self::Failed(failure),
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

    /// Close all active subscriptions with an error and clear the registry. WebSocket clients
    /// get the error as the operation's result, never a retryable close: a caller that wants
    /// the connections closed, like on shutdown, closes them itself.
    pub fn close_all_with_error(&self, errors: Vec<GraphQLError>) {
        let item = SubscriptionEvent::Error {
            errors,
            retryable_close: None,
        };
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
    fn a_failure_keeps_its_retryable_close() {
        let event = SubscriptionEvent::from(SubscriptionItem::Failure(SubscriptionFailure {
            payload: Bytes::from_static(b"failure"),
            error: GraphQLError::from_message_and_code("failure", "SUBGRAPH_REQUEST_FAILURE"),
            retryable_close: Some(RetryableClose::ServiceUnavailable),
        }));
        let SubscriptionEvent::Failed(failure) = event else {
            panic!("expected a failed event, got {event:?}");
        };
        assert_eq!(failure.payload, Bytes::from_static(b"failure"));
        assert_eq!(
            failure.retryable_close,
            Some(RetryableClose::ServiceUnavailable)
        );
        assert_eq!(
            failure.error.extensions.code.as_deref(),
            Some("SUBGRAPH_REQUEST_FAILURE")
        );
    }

    #[test]
    fn an_event_is_raw() {
        let event = SubscriptionEvent::from(SubscriptionItem::Event(b"event".to_vec()));
        assert!(matches!(event, SubscriptionEvent::Raw(data) if data == "event"));
    }

    #[tokio::test]
    async fn closing_all_subscriptions_is_never_a_retryable_close() {
        let subscriptions = ActiveSubscriptions::new(4);
        let (_handle, mut receiver) = subscriptions.register(None);
        subscriptions.close_all_with_error(vec![GraphQLError::from_message_and_code(
            "shutting down",
            "SHUTTING_DOWN",
        )]);
        let event = receiver.recv().await.expect("the error is sent");
        assert!(
            matches!(
                event,
                SubscriptionEvent::Error {
                    retryable_close: None,
                    ..
                }
            ),
            "{event:?}"
        );
    }
}
