use std::{sync::Arc, time::Instant};

use async_trait::async_trait;
use bytes::Bytes;
use dashmap::DashMap;
use futures::{
    stream::{self, BoxStream, SelectAll},
    StreamExt,
};
use tokio::sync::broadcast;
use tokio_stream::wrappers::{errors::BroadcastStreamRecvError, BroadcastStream};

use crate::telemetry::metrics::provider_metrics::ProviderMetrics;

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

#[derive(Clone)]
pub(super) struct MemoryProvider {
    senders: Arc<DashMap<String, broadcast::Sender<Bytes>>>,
    metrics: Arc<ProviderMetrics>,
}

impl MemoryProvider {
    pub(super) fn new(metrics: ProviderMetrics) -> Self {
        Self {
            senders: Arc::default(),
            metrics: Arc::new(metrics),
        }
    }

    #[cfg(any(test, feature = "testing"))]
    pub(super) fn publish(&self, channel: &str, message: Bytes) -> bool {
        let sent = self
            .senders
            .get(channel)
            .is_some_and(|tx| tx.send(message).is_ok());
        if sent {
            self.metrics.record_message_received();
        }
        sent
    }
}

struct MemorySubscription {
    provider: MemoryProvider,
    channels: Vec<String>,
    receivers: SelectAll<BroadcastStream<Bytes>>,
}

impl Drop for MemorySubscription {
    fn drop(&mut self) {
        let started = Instant::now();
        let metrics = &self.provider.metrics;
        self.receivers.clear();
        metrics.add_listeners(-(self.channels.len() as i64));
        for channel in &self.channels {
            if self
                .provider
                .senders
                .remove_if(channel, |_, tx| tx.receiver_count() == 0)
                .is_some()
            {
                metrics.add_channels(-1);
            }
        }
        metrics.record_unsubscribe(started.elapsed(), true);
    }
}

#[async_trait]
impl EventProvider for MemoryProvider {
    async fn subscribe(
        &self,
        channels: &[String],
    ) -> Result<BoxStream<'static, Result<Bytes, EventProviderError>>, EventProviderError> {
        let started = Instant::now();
        let receivers = stream::select_all(channels.iter().map(|channel| {
            let sender = self.senders.entry(channel.clone()).or_insert_with(|| {
                self.metrics.add_channels(1);
                broadcast::channel(128).0
            });
            BroadcastStream::new(sender.subscribe())
        }));
        let mut subscription = MemorySubscription {
            provider: self.clone(),
            channels: channels.to_vec(),
            receivers,
        };
        self.metrics.add_listeners(channels.len() as i64);
        self.metrics.record_subscribe(started.elapsed(), true);
        Ok(Box::pin(async_stream::stream! {
            while let Some(message) = subscription.receivers.next().await {
                match message {
                    Ok(bytes) => yield Ok(bytes),
                    Err(BroadcastStreamRecvError::Lagged(n)) => {
                        subscription.provider.metrics.record_messages_dropped("lagged", n);
                    }
                }
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::{metrics::MeterProvider as _, KeyValue};
    use opentelemetry_sdk::metrics::{
        data::{AggregatedMetrics, MetricData},
        InMemoryMetricExporter, PeriodicReader, SdkMeterProvider,
    };

    struct ProviderProbe {
        provider: SdkMeterProvider,
        exporter: InMemoryMetricExporter,
        bus: MemoryProvider,
    }

    impl ProviderProbe {
        fn new() -> Self {
            let exporter = InMemoryMetricExporter::default();
            let provider = SdkMeterProvider::builder()
                .with_reader(PeriodicReader::builder(exporter.clone()).build())
                .build();
            let bus =
                MemoryProvider::new(ProviderMetrics::new(Some(&provider.meter("test")), "bus"));
            Self {
                provider,
                exporter,
                bus,
            }
        }

        fn assert_metric(&self, suffix: &str, expected: u64, extra: &[KeyValue]) {
            let name = format!("hive.router.event_providers.{suffix}");
            self.exporter.reset();
            self.provider.force_flush().unwrap();
            let exported = self.exporter.get_finished_metrics().unwrap();
            let metric = exported
                .iter()
                .flat_map(|batch| batch.scope_metrics())
                .flat_map(|scope| scope.metrics())
                .find(|metric| metric.name() == name)
                .unwrap_or_else(|| panic!("missing metric {name}"));
            let (value, attrs): (_, Vec<KeyValue>) = match metric.data() {
                AggregatedMetrics::U64(MetricData::Gauge(gauge)) => {
                    let point = gauge.data_points().next().unwrap();
                    (point.value(), point.attributes().cloned().collect())
                }
                AggregatedMetrics::I64(MetricData::Sum(sum)) => {
                    let point = sum.data_points().next().unwrap();
                    (
                        point.value().try_into().unwrap(),
                        point.attributes().cloned().collect(),
                    )
                }
                AggregatedMetrics::U64(MetricData::Sum(sum)) => {
                    let point = sum.data_points().next().unwrap();
                    (point.value(), point.attributes().cloned().collect())
                }
                AggregatedMetrics::F64(MetricData::Histogram(histogram)) => {
                    let point = histogram.data_points().next().unwrap();
                    (point.count(), point.attributes().cloned().collect())
                }
                _ => panic!("unexpected metric type for {name}"),
            };
            assert_eq!(value, expected, "{name}");
            assert_eq!(attrs.len(), 1 + extra.len());
            assert!(attrs.contains(&KeyValue::new("event_provider.name", "bus")));
            assert!(extra.iter().all(|attr| attrs.contains(attr)));
        }
    }

    #[test]
    fn provider_metrics_record_connection_state_and_errors() {
        let probe = ProviderProbe::new();
        let metrics = &probe.bus.metrics;
        metrics.set_connected(false);
        probe.assert_metric("connected", 0, &[]);
        metrics.set_connected(true);
        metrics.record_reconnect();
        probe.assert_metric("connected", 1, &[]);
        probe.assert_metric("reconnects_total", 1, &[]);

        metrics.record_subscribe(std::time::Duration::ZERO, false);
        metrics.record_unsubscribe(std::time::Duration::ZERO, false);
        let error = [KeyValue::new("outcome", "error")];
        probe.assert_metric("subscribe.duration", 1, &error);
        probe.assert_metric("unsubscribe.duration", 1, &error);
    }

    #[tokio::test]
    async fn skips_lagged_messages_without_unsubscribing() {
        let probe = ProviderProbe::new();
        let bus = &probe.bus;
        let mut stream = bus.subscribe(&["a".into()]).await.unwrap();
        for id in 0..131 {
            assert!(bus.publish("a", id.to_string().into()));
        }
        assert_eq!(stream.next().await.unwrap().unwrap(), "3");
        probe.assert_metric(
            "messages.dropped_total",
            3,
            &[KeyValue::new("reason", "lagged")],
        );
        probe.assert_metric("messages.received_total", 131, &[]);
    }

    #[tokio::test]
    async fn merges_channels_until_the_last_subscriber_leaves() {
        let probe = ProviderProbe::new();
        let bus = &probe.bus;
        let active = |channels, listeners| {
            probe.assert_metric("channels.active", channels, &[]);
            probe.assert_metric("listeners.active", listeners, &[]);
        };
        let mut first = bus.subscribe(&["a".into(), "b".into()]).await.unwrap();
        let mut second = bus.subscribe(&["b".into()]).await.unwrap();
        active(2, 3);
        assert!(bus.publish("a", "one".into()));
        assert_eq!(first.next().await.unwrap().unwrap(), "one");
        assert!(bus.publish("b", "two".into()));
        assert_eq!(first.next().await.unwrap().unwrap(), "two");
        drop(first);
        assert_eq!(second.next().await.unwrap().unwrap(), "two");
        assert_eq!(bus.senders.len(), 1);
        active(1, 1);
        drop(second);
        assert!(bus.senders.is_empty());
        active(0, 0);
        probe.assert_metric("messages.received_total", 2, &[]);
        let success = [KeyValue::new("outcome", "success")];
        probe.assert_metric("subscribe.duration", 2, &success);
        probe.assert_metric("unsubscribe.duration", 2, &success);
    }
}
