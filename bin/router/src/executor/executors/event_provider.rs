//! Implement an event provider with the types in `hive_router::plugins::event_provider`.
//! The module also re-exports [`BoxStream`] for the [`EventProvider::subscribe`] signature.

use std::{collections::HashMap, sync::Arc};

use async_trait::async_trait;
use bytes::Bytes;
pub use futures::stream::BoxStream;

pub(crate) type EventProviders = HashMap<String, Arc<dyn EventProvider>>;

/// A client-visible failure. Never include channel names or message contents.
#[derive(Debug, thiserror::Error)]
#[error("Event provider failed: {0}")]
pub struct EventProviderError(String);

impl EventProviderError {
    /// Creates an error with a message that is safe to show to the client.
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// A subscription prepared by the router for an event subgraph.
#[derive(Debug, Clone, Copy)]
pub struct EventSubscription<'a> {
    channels: &'a [String],
    subgraph_name: &'a str,
}

impl<'a> EventSubscription<'a> {
    /// Creates a subscription, for example to test a provider without a router.
    pub fn new(channels: &'a [String], subgraph_name: &'a str) -> Self {
        Self {
            channels,
            subgraph_name,
        }
    }

    /// The rendered, deduplicated literal channel names, at most 100 per subscription.
    pub fn channels(&self) -> &'a [String] {
        self.channels
    }

    /// The name of the subgraph that owns the subscription field.
    pub fn subgraph_name(&self) -> &'a str {
        self.subgraph_name
    }
}

/// A raw event. The router decodes the payload according to the field's `@eventStream` format.
pub struct EventMessage {
    payload: Bytes,
}

impl EventMessage {
    /// Wraps a JSON or MessagePack payload without decoding it.
    pub fn new(payload: impl Into<Bytes>) -> Self {
        Self {
            payload: payload.into(),
        }
    }

    /// The raw payload.
    pub fn payload(&self) -> &Bytes {
        &self.payload
    }
}

/// The router calls `subscribe` once per upstream event subscription with all rendered channels.
/// When `traffic_shaping.router.dedupe.enabled` is set, identical subscriptions can share
/// one call unless the original `@eventStream` definition reads `$context`. The router decides
/// this before [`on_subgraph_execute`](crate::plugins::plugin_trait::RouterPlugin::on_subgraph_execute).
/// Providers should multiplex subscribers to the same channel onto a shared upstream subscription.
///
/// - Channel names can contain client arguments. Treat them literally, never as NATS
///   wildcards, Redis `PSUBSCRIBE` globs or Kafka `^` regular expressions.
/// - The router can drop the setup future when the subgraph timeout expires or a WebSocket
///   client sends `complete`. Roll back partial registrations in either case. Dropping the
///   returned stream must unsubscribe the subscriber even if the stream was never polled.
/// - Delivery is best effort. Handle reconnects and recoverable failures internally.
///   Skip messages lost to lag and reserve errors for failures that terminate the subscription.
///   The router also drops messages when its downstream subscription buffer is full.
/// - Each router replica must receive events independently. Never share a Kafka consumer
///   group or JetStream durable consumer across replicas.
/// - Plugin initialization (`on_plugin_init`) is synchronous. Connect lazily in `subscribe`
///   or register a background task, which starts only if the plugin initializes and stays
///   enabled. Perform asynchronous cleanup in the plugin's `on_shutdown`.
#[async_trait]
pub trait EventProvider: Send + Sync {
    /// Subscribes to all channels and delivers their raw messages in a single stream.
    async fn subscribe(
        &self,
        subscription: &EventSubscription<'_>,
    ) -> Result<BoxStream<'static, Result<EventMessage, EventProviderError>>, EventProviderError>;
}
