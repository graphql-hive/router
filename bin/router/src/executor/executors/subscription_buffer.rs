use crate::telemetry::{logging::targets, request_scope::RequestTaskScope};
use futures::stream::{BoxStream, Stream};
use futures_util::StreamExt;
use ntex::rt;
use tokio::sync::mpsc;
use tracing::debug;

use crate::telemetry::metrics::subscription_metrics::SubscriptionTransport;
use crate::telemetry::TelemetryContext;

use crate::executor::executors::error::SubgraphExecutorError;
use crate::executor::response::subgraph_response::SubgraphResponse;

type SubscriptionItem = Result<SubgraphResponse<'static>, SubgraphExecutorError>;

pub(super) const EVENTS: &str = "events";

/// Outcome of `try_send_or_drop`, so callers can decide what to do about a closed receiver
/// (the full/dropped case needs no follow-up, it's already been recorded).
pub enum SendOutcome {
    Sent,
    Dropped,
    Closed,
}

/// Central place to handle a full or closed bounded channel when forwarding a single
/// subscription message. On `Full`, the message is dropped (consumer too slow) and recorded
/// via `record_message_dropped`, but the channel/subscription stays alive, mirroring
/// broadcast::Lagged semantics. On `Closed`, the caller is told so it can tear down its side.
pub fn try_send_or_drop<T>(
    tx: &mpsc::Sender<T>,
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
    tx: &mpsc::Sender<T>,
    item: T,
    telemetry_context: &TelemetryContext,
    transport: &'static str,
    subgraph_name: &str,
    endpoint: &str,
) -> SendOutcome {
    match tx.try_send(item) {
        Ok(()) => SendOutcome::Sent,
        Err(mpsc::error::TrySendError::Full(_)) => {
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
            SendOutcome::Dropped
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            // expected teardown path: fires once all downstream clients have
            // unsubscribed/disconnected and the receiver was dropped.
            // not an error, just means there's nothing left to forward to.
            // TODO: since this is expected, is the debug log even necessary?
            debug!(
                target: targets::SUBSCRIPTIONS,
                subgraph = subgraph_name, endpoint = %endpoint,
                "Subscription buffer for subgraph has no more receivers, all consumers disconnected or unsubscribed; stopping upstream drain",
            );
            SendOutcome::Closed
        }
    }
}

/// Forwards events from `source` into `tx`, dropping events when the channel is full so
/// the emitting subgraph is never throttled by a slow consumer (entity resolution, slow client,
/// broadcaster lag). A terminal error waits for space after the buffered events. Returns when
/// the source ends, an error is forwarded or the consumer drops the receiver.
///
/// Use this directly when the source is non-Send (e.g. a websocket client holding Rc/RefCell)
/// and must be driven on the caller's local runtime task. For Send sources prefer `buffered`,
/// which spawns the drainer for you.
pub async fn drain_into<S>(
    source: S,
    tx: mpsc::Sender<SubscriptionItem>,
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
    tx: mpsc::Sender<Result<T, E>>,
    telemetry_context: &TelemetryContext,
    transport: &'static str,
    subgraph_name: &str,
    endpoint: &str,
) {
    loop {
        // waiting only for source.next() keeps a silent upstream operation alive after the
        // receiver is dropped, so watch tx.closed() to cancel it immediately
        tokio::select! {
            item = source.next() => {
                let Some(item) = item else {
                    break;
                };
                if item.is_err() {
                    drop(source);
                    let _ = tx.send(item).await;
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
            _ = tx.closed() => break,
        }
    }
}

/// Decouple a Send subscription source from its slow consumer so the emitting subgraph is never
/// throttled by downstream latency. Spawns a drainer that forwards `source` into a bounded
/// channel with drop-on-full semantics (see `drain_into`) and returns the consumer-side stream.
///
/// `buffer_size` is the channel capacity. Pass `1` for minimal buffering with immediate drop
/// under backpressure.
pub fn buffered<S>(
    source: S,
    buffer_size: usize,
    telemetry_context: std::sync::Arc<TelemetryContext>,
    transport: SubscriptionTransport,
    subgraph_name: String,
    endpoint: String,
) -> BoxStream<'static, SubscriptionItem>
where
    S: Stream<Item = SubscriptionItem> + Unpin + 'static,
{
    buffered_results(
        source,
        buffer_size,
        telemetry_context,
        transport.as_str(),
        subgraph_name,
        endpoint,
    )
}

pub(super) fn buffered_results<T: Send + 'static, E: Send + 'static>(
    source: impl Stream<Item = Result<T, E>> + 'static,
    buffer_size: usize,
    telemetry_context: std::sync::Arc<TelemetryContext>,
    transport: &'static str,
    subgraph_name: String,
    endpoint: String,
) -> BoxStream<'static, Result<T, E>> {
    let (tx, mut rx) = mpsc::channel(buffer_size);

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
    async fn full_buffer_drops_events_but_not_the_terminal_error() {
        let (tx, source) = futures::channel::mpsc::unbounded();
        for item in [
            Ok(SubgraphResponse::default()),
            Ok(SubgraphResponse::default()),
            Err(SubgraphExecutorError::WebSocketArbiterChannelClosed),
            Err(SubgraphExecutorError::WebSocketArbiterChannelClosed),
        ] {
            tx.unbounded_send(item).unwrap();
        }
        let mut stream = buffered(
            source,
            1,
            TelemetryContext::from_propagation_config(&Default::default(), &Default::default())
                .into(),
            SubscriptionTransport::WebSocket,
            "reviews".into(),
            "ws://subgraph".into(),
        );
        assert!(matches!(stream.next().await, Some(Ok(_))));
        assert!(tx.is_closed());
        assert!(matches!(
            stream.next().await,
            Some(Err(SubgraphExecutorError::WebSocketArbiterChannelClosed))
        ));
        assert!(stream.next().await.is_none());
    }
}
