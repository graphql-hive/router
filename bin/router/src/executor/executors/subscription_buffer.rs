use crate::config::subscriptions::{SubgraphBufferConfig, SubgraphBufferOverflow};
use crate::telemetry::{logging::targets, request_scope::RequestTaskScope};
use futures::stream::{BoxStream, Stream};
use futures_util::StreamExt;
use ntex::rt;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use tokio::sync::mpsc;
use tracing::debug;

use crate::telemetry::metrics::subscription_metrics::SubscriptionTransport;
use crate::telemetry::TelemetryContext;

use crate::executor::executors::error::SubgraphExecutorError;
use crate::executor::response::subgraph_response::SubgraphResponse;

type SubscriptionItem = Result<SubgraphResponse<'static>, SubgraphExecutorError>;

pub(super) const EVENTS: &str = "events";

pub struct Sender<T> {
    queue: Arc<Mutex<VecDeque<T>>>,
    pub(super) ready: mpsc::Sender<()>,
    buffer: SubgraphBufferConfig,
}

// derive would require T: Clone
impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        Self {
            queue: self.queue.clone(),
            ready: self.ready.clone(),
            buffer: self.buffer,
        }
    }
}

pub(crate) struct Receiver<T> {
    queue: Arc<Mutex<VecDeque<T>>>,
    ready: mpsc::Receiver<()>,
}

pub(crate) fn channel<T>(buffer: SubgraphBufferConfig) -> (Sender<T>, Receiver<T>) {
    let queue = Arc::new(Mutex::new(VecDeque::new()));
    // the channel only wakes the consumer and signals disconnects. the queue owns the events
    // so a producer can replace the oldest one without racing the consumer.
    let (tx, rx) = mpsc::channel(1);
    (
        Sender {
            queue: queue.clone(),
            ready: tx,
            buffer,
        },
        Receiver { queue, ready: rx },
    )
}

impl<T> Sender<T> {
    pub(crate) fn try_send(&self, item: T) -> SendOutcome {
        if self.ready.is_closed() {
            return SendOutcome::Closed;
        }
        let mut queue = self.queue.lock().unwrap();
        if queue.len() == self.buffer.capacity {
            if self.buffer.overflow == SubgraphBufferOverflow::DropOldest {
                queue.pop_front();
                queue.push_back(item);
            }
            return SendOutcome::Dropped;
        }
        queue.push_back(item);
        if queue.len() == 1 {
            drop(queue);
            let _ = self.ready.try_send(());
        }
        SendOutcome::Sent
    }

    pub(crate) fn finish(self, item: T) {
        // terminal errors follow the buffered events and never compete for their slots
        self.queue.lock().unwrap().push_back(item);
        let _ = self.ready.try_send(());
    }
}

impl<T> Receiver<T> {
    pub(crate) async fn recv(&mut self) -> Option<T> {
        tokio::task::consume_budget().await;
        loop {
            if let Some(item) = self.queue.lock().unwrap().pop_front() {
                return Some(item);
            }
            self.ready.recv().await?;
        }
    }
}

/// Outcome of `try_send_or_drop`, so callers can decide what to do about a closed receiver
/// (the full/dropped case needs no follow-up, it's already been recorded).
pub enum SendOutcome {
    Sent,
    Dropped,
    Closed,
}

/// Central place to handle a full or closed bounded channel when forwarding a single
/// subscription message. On `Full`, one message is dropped according to the overflow policy and recorded
/// via `record_message_dropped_for`, but the channel/subscription stays alive, mirroring
/// broadcast::Lagged semantics. On `Closed`, the caller is told so it can tear down its side.
pub fn try_send_or_drop<T>(
    tx: &Sender<T>,
    item: T,
    telemetry_context: &TelemetryContext,
    transport: SubscriptionTransport,
    subgraph_name: &str,
    endpoint: &str,
) -> SendOutcome {
    send(
        tx,
        item,
        telemetry_context,
        transport.as_str(),
        subgraph_name,
        endpoint,
    )
}

fn send<T>(
    tx: &Sender<T>,
    item: T,
    telemetry_context: &TelemetryContext,
    transport: &'static str,
    subgraph_name: &str,
    endpoint: &str,
) -> SendOutcome {
    let outcome = tx.try_send(item);
    match outcome {
        SendOutcome::Sent => {}
        SendOutcome::Dropped => {
            // drop the message but keep the subscription alive, same as broadcast::Lagged
            // NOTE: not warn to avoid log spam with an active slow consumer. users should rely
            // on the dropped_messages metric to detect slow consumers and tune accordingly
            debug!(
                target: targets::SUBSCRIPTIONS,
                subgraph = subgraph_name, endpoint = %endpoint,
                "Consumer for subgraph is too slow, dropping message",
            );

            telemetry_context
                .metrics
                .subscriptions
                .record_message_dropped_for(transport);
        }
        SendOutcome::Closed => {
            // expected teardown path: fires once all downstream clients have
            // unsubscribed/disconnected and the receiver was dropped.
            // not an error, just means there's nothing left to forward to.
            // TODO: since this is expected, is the debug log even necessary?
            debug!(
                target: targets::SUBSCRIPTIONS,
                subgraph = subgraph_name, endpoint = %endpoint,
                "Subscription buffer for subgraph has no more receivers, all consumers disconnected or unsubscribed; stopping upstream drain",
            );
        }
    }
    outcome
}

/// Forwards events from `source` into `tx`, dropping events when the channel is full so
/// the emitting subgraph is never throttled by a slow consumer (entity resolution, slow client,
/// broadcaster lag). A terminal error follows the buffered events without taking a slot. Returns
/// when the source ends, an error is forwarded or the consumer drops the receiver.
///
/// Use this directly when the source is non-Send (e.g. a websocket client holding Rc/RefCell)
/// and must be driven on the caller's local runtime task. For Send sources prefer `buffered`,
/// which spawns the drainer for you.
pub async fn drain_into<S>(
    source: S,
    tx: Sender<SubscriptionItem>,
    telemetry_context: &TelemetryContext,
    transport: SubscriptionTransport,
    subgraph_name: &str,
    endpoint: &str,
) where
    S: Stream<Item = SubscriptionItem> + Unpin,
{
    drain_results(
        source,
        tx,
        telemetry_context,
        transport.as_str(),
        subgraph_name,
        endpoint,
    )
    .await;
}

async fn drain_results<T, E>(
    mut source: impl Stream<Item = Result<T, E>> + Unpin,
    tx: Sender<Result<T, E>>,
    telemetry_context: &TelemetryContext,
    transport: &'static str,
    subgraph_name: &str,
    endpoint: &str,
) {
    loop {
        // waiting only for source.next() keeps a silent upstream operation alive after the
        // receiver is dropped, so watch tx.ready.closed() to cancel it immediately
        tokio::select! {
            item = source.next() => {
                let Some(item) = item else {
                    break;
                };
                // a provider or transport error is terminal, not a message we can skip under backpressure
                if item.is_err() {
                    tx.finish(item);
                    break;
                }
                if matches!(
                    send(
                        &tx,
                        item,
                        telemetry_context,
                        transport,
                        subgraph_name,
                        endpoint
                    ),
                    SendOutcome::Closed
                ) {
                    break;
                }
            }
            _ = tx.ready.closed() => break,
        }
    }
}

/// Decouple a Send subscription source from its slow consumer so the emitting subgraph is never
/// throttled by downstream latency. Spawns a drainer that forwards `source` into a bounded
/// channel with drop-on-full semantics (see `drain_into`) and returns the consumer-side stream.
///
/// `buffer` sets the channel capacity and determines which event to drop under backpressure.
pub fn buffered<S>(
    source: S,
    buffer: SubgraphBufferConfig,
    telemetry_context: Arc<TelemetryContext>,
    transport: SubscriptionTransport,
    subgraph_name: String,
    endpoint: String,
) -> BoxStream<'static, SubscriptionItem>
where
    S: Stream<Item = SubscriptionItem> + Unpin + 'static,
{
    buffered_results(
        source,
        buffer,
        telemetry_context,
        transport.as_str(),
        subgraph_name,
        endpoint,
    )
}

pub(super) fn buffered_results<T: Send + 'static, E: Send + 'static>(
    source: impl Stream<Item = Result<T, E>> + 'static,
    buffer: SubgraphBufferConfig,
    telemetry_context: Arc<TelemetryContext>,
    transport: &'static str,
    subgraph_name: String,
    endpoint: String,
) -> BoxStream<'static, Result<T, E>> {
    let (tx, mut rx) = channel(buffer);

    // ntex::rt::spawn keeps the drainer on the local ntex runtime, matching the rest of the
    // subscription pipeline. the logging context is carried over so logs / access log stay correlated
    // with the request that opened the subscription.
    let request_scope = RequestTaskScope::capture();
    drop(rt::spawn(request_scope.scope(async move {
        drain_results(
            std::pin::pin!(source),
            tx,
            &telemetry_context,
            transport,
            &subgraph_name,
            &endpoint,
        )
        .await;
    })));

    Box::pin(async_stream::stream! {
        while let Some(item) = rx.recv().await {
            yield item;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[ntex::test]
    async fn overflow_keeps_the_selected_events_and_delivers_the_terminal_error() {
        let telemetry = Arc::new(TelemetryContext::from_propagation_config(
            &Default::default(),
            &Default::default(),
        ));
        for (overflow, expected) in [
            (
                SubgraphBufferOverflow::DropNewest,
                [Ok(1), Ok(2), Err("closed")],
            ),
            (
                SubgraphBufferOverflow::DropOldest,
                [Ok(2), Ok(3), Err("closed")],
            ),
        ] {
            let stream = buffered_results(
                futures::stream::iter([Ok(1), Ok(2), Ok(3), Err("closed"), Ok(4)]),
                SubgraphBufferConfig {
                    capacity: 2,
                    overflow,
                },
                telemetry.clone(),
                SubscriptionTransport::WebSocket.as_str(),
                "quotes".into(),
                String::new(),
            );
            assert_eq!(stream.collect::<Vec<_>>().await, expected);
        }
    }
}
