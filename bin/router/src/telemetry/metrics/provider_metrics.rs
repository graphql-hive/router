//! Metrics for a named event provider. Channel names may contain user data and are never labels.

use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Instant,
};

use async_trait::async_trait;
use dashmap::DashMap;
use futures::{stream::BoxStream, Stream};
use opentelemetry::{
    metrics::{Counter, Histogram, Meter, UpDownCounter},
    KeyValue,
};

use crate::executor::executors::event_provider::{
    EventMessage, EventProvider, EventProviderError, EventSubscription,
};
#[cfg(debug_assertions)]
use crate::telemetry::metrics::catalog::debug_assert_attrs;
use crate::telemetry::metrics::catalog::{labels, names, units};

pub(crate) struct ProviderMetrics {
    attrs: [KeyValue; 1],
    channel_counts: DashMap<String, usize>,
    channels: UpDownCounter<i64>,
    listeners: UpDownCounter<i64>,
    received: Counter<u64>,
    subscribe_duration: Histogram<f64>,
    unsubscribe_duration: Histogram<f64>,
}

impl ProviderMetrics {
    pub(crate) fn wrap(
        meter: &Meter,
        name: &str,
        provider: Arc<dyn EventProvider>,
    ) -> Arc<dyn EventProvider> {
        let attrs = [KeyValue::new(
            labels::EVENT_PROVIDER_NAME,
            Arc::<str>::from(name),
        )];
        #[cfg(debug_assertions)]
        for metric in [
            names::EVENT_PROVIDERS_CHANNELS_ACTIVE,
            names::EVENT_PROVIDERS_LISTENERS_ACTIVE,
            names::EVENT_PROVIDERS_MESSAGES_RECEIVED_TOTAL,
        ] {
            debug_assert_attrs(metric, &attrs);
        }
        let metrics = Self {
            attrs,
            channel_counts: DashMap::new(),
            channels: meter
                .i64_up_down_counter(names::EVENT_PROVIDERS_CHANNELS_ACTIVE)
                .with_description("Distinct event channels with at least one listener.")
                .with_unit(units::CHANNELS)
                .build(),
            listeners: meter
                .i64_up_down_counter(names::EVENT_PROVIDERS_LISTENERS_ACTIVE)
                .with_description("Active event listeners, counted once per subscribed channel.")
                .with_unit(units::LISTENERS)
                .build(),
            received: meter
                .u64_counter(names::EVENT_PROVIDERS_MESSAGES_RECEIVED_TOTAL)
                .with_description("Messages delivered to subscriptions after provider fan-out.")
                .with_unit(units::MESSAGES)
                .build(),
            subscribe_duration: meter
                .f64_histogram(names::EVENT_PROVIDERS_SUBSCRIBE_DURATION)
                .with_description("Time spent subscribing to an event provider, by outcome.")
                .with_unit(units::SECONDS)
                .build(),
            unsubscribe_duration: meter
                .f64_histogram(names::EVENT_PROVIDERS_UNSUBSCRIBE_DURATION)
                .with_description("Time spent dropping an event provider stream, by outcome.")
                .with_unit(units::SECONDS)
                .build(),
        };
        Arc::new(MeteredProvider {
            provider,
            metrics: Arc::new(metrics),
        })
    }

    fn outcome_attrs(&self, succeeded: bool) -> [KeyValue; 2] {
        let outcome = if succeeded { "success" } else { "error" };
        [
            self.attrs[0].clone(),
            KeyValue::new(labels::OUTCOME, outcome),
        ]
    }
}

struct MeteredProvider {
    provider: Arc<dyn EventProvider>,
    metrics: Arc<ProviderMetrics>,
}

// record failed setup even when a subgraph timeout cancels the future
struct SubscribeTimer<'a> {
    metrics: &'a ProviderMetrics,
    started: Instant,
    succeeded: bool,
}

impl Drop for SubscribeTimer<'_> {
    fn drop(&mut self) {
        let attrs = self.metrics.outcome_attrs(self.succeeded);
        #[cfg(debug_assertions)]
        debug_assert_attrs(names::EVENT_PROVIDERS_SUBSCRIBE_DURATION, &attrs);
        self.metrics
            .subscribe_duration
            .record(self.started.elapsed().as_secs_f64(), &attrs);
    }
}

#[async_trait]
impl EventProvider for MeteredProvider {
    async fn subscribe(
        &self,
        subscription: &EventSubscription<'_>,
    ) -> Result<BoxStream<'static, Result<EventMessage, EventProviderError>>, EventProviderError>
    {
        let metrics = &self.metrics;
        let mut timer = SubscribeTimer {
            metrics,
            started: Instant::now(),
            succeeded: false,
        };
        let stream = self.provider.subscribe(subscription).await?;
        timer.succeeded = true;
        drop(timer);

        for channel in subscription.channels {
            let mut count = metrics.channel_counts.entry(channel.clone()).or_default();
            *count += 1;
            if *count == 1 {
                metrics.channels.add(1, &metrics.attrs);
            }
        }
        metrics
            .listeners
            .add(subscription.channels.len() as i64, &metrics.attrs);
        Ok(Box::pin(MeteredStream {
            metrics: metrics.clone(),
            channels: subscription.channels.to_vec(),
            stream: Some(stream),
        }))
    }
}

struct MeteredStream {
    metrics: Arc<ProviderMetrics>,
    channels: Vec<String>,
    stream: Option<BoxStream<'static, Result<EventMessage, EventProviderError>>>,
}

impl Stream for MeteredStream {
    type Item = Result<EventMessage, EventProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let next = self.stream.as_mut().unwrap().as_mut().poll_next(cx);
        if matches!(next, Poll::Ready(Some(Ok(_)))) {
            self.metrics.received.add(1, &self.metrics.attrs);
        }
        next
    }
}

impl Drop for MeteredStream {
    fn drop(&mut self) {
        let metrics = &self.metrics;
        let started = Instant::now();
        drop(self.stream.take());
        let elapsed = started.elapsed();
        let attrs = metrics.outcome_attrs(true);
        #[cfg(debug_assertions)]
        debug_assert_attrs(names::EVENT_PROVIDERS_UNSUBSCRIBE_DURATION, &attrs);
        metrics
            .unsubscribe_duration
            .record(elapsed.as_secs_f64(), &attrs);

        metrics
            .listeners
            .add(-(self.channels.len() as i64), &metrics.attrs);
        for channel in &self.channels {
            if metrics
                .channel_counts
                .remove_if_mut(channel, |_, count| {
                    *count -= 1;
                    *count == 0
                })
                .is_some()
            {
                metrics.channels.add(-1, &metrics.attrs);
            }
        }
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
        bus: Arc<dyn EventProvider>,
    }

    impl ProviderProbe {
        fn new() -> Self {
            let exporter = InMemoryMetricExporter::default();
            let provider = SdkMeterProvider::builder()
                .with_reader(PeriodicReader::builder(exporter.clone()).build())
                .build();
            let bus = ProviderMetrics::wrap(&provider.meter("test"), "bus", Arc::new(TestProvider));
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

    struct TestProvider;

    #[async_trait]
    impl EventProvider for TestProvider {
        async fn subscribe(
            &self,
            subscription: &EventSubscription<'_>,
        ) -> Result<BoxStream<'static, Result<EventMessage, EventProviderError>>, EventProviderError>
        {
            match subscription.subgraph_name {
                "offline" => Err(EventProviderError::new("offline")),
                "slow" => futures::future::pending().await,
                _ => Ok(Box::pin(futures::stream::iter([
                    Ok(EventMessage::new("event")),
                    Err(EventProviderError::new("disconnected")),
                ]))),
            }
        }
    }

    #[tokio::test]
    async fn counts_failed_and_cancelled_setup() {
        use futures::FutureExt;
        let probe = ProviderProbe::new();
        let mut subscription = EventSubscription {
            channels: &["a".into()],
            subgraph_name: "offline",
        };
        assert!(probe.bus.subscribe(&subscription).await.is_err());
        subscription.subgraph_name = "slow";
        assert!(probe.bus.subscribe(&subscription).now_or_never().is_none());
        probe.assert_metric(
            "subscribe.duration",
            2,
            &[KeyValue::new("outcome", "error")],
        );
    }

    #[tokio::test]
    async fn counts_deliveries_and_releases_channels_even_for_unpolled_streams() {
        use futures::StreamExt;
        let probe = ProviderProbe::new();
        let active = |channels, listeners| {
            probe.assert_metric("channels.active", channels, &[]);
            probe.assert_metric("listeners.active", listeners, &[]);
        };
        let subscription = EventSubscription {
            channels: &["a".into(), "b".into()],
            subgraph_name: "events",
        };
        let mut first = probe.bus.subscribe(&subscription).await.unwrap();
        let unpolled = probe.bus.subscribe(&subscription).await.unwrap();
        let mut second = probe
            .bus
            .subscribe(&EventSubscription {
                channels: &["b".into()],
                ..subscription
            })
            .await
            .unwrap();
        active(2, 5);
        drop(unpolled);
        active(2, 3);
        assert!(first.next().await.unwrap().is_ok());
        drop(first);
        active(1, 1);
        assert!(second.next().await.unwrap().is_ok());
        assert!(second.next().await.unwrap().is_err());
        drop(second);
        active(0, 0);
        probe.assert_metric("messages.received_total", 2, &[]);
        let success = [KeyValue::new("outcome", "success")];
        probe.assert_metric("subscribe.duration", 3, &success);
        probe.assert_metric("unsubscribe.duration", 3, &success);
    }
}
