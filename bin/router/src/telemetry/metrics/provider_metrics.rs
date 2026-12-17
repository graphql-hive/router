//! Metrics for a named event provider. Channel names may contain user data and are never labels.

use std::{sync::Arc, time::Duration};

use opentelemetry::{
    metrics::{Counter, Gauge, Histogram, Meter, UpDownCounter},
    KeyValue,
};

#[cfg(debug_assertions)]
use crate::telemetry::metrics::catalog::debug_assert_attrs;
use crate::telemetry::metrics::catalog::{labels, names, units};

pub struct ProviderMetrics {
    attrs: [KeyValue; 1],
    connected: Option<Gauge<u64>>,
    reconnects: Option<Counter<u64>>,
    channels: Option<UpDownCounter<i64>>,
    listeners: Option<UpDownCounter<i64>>,
    received: Option<Counter<u64>>,
    dropped: Option<Counter<u64>>,
    subscribe_duration: Option<Histogram<f64>>,
    unsubscribe_duration: Option<Histogram<f64>>,
}

impl ProviderMetrics {
    pub fn new(meter: Option<&Meter>, name: &str) -> Self {
        let attrs = [KeyValue::new(
            labels::EVENT_PROVIDER_NAME,
            Arc::<str>::from(name),
        )];
        #[cfg(debug_assertions)]
        for metric in [
            names::EVENT_PROVIDERS_CONNECTED,
            names::EVENT_PROVIDERS_RECONNECTS_TOTAL,
            names::EVENT_PROVIDERS_CHANNELS_ACTIVE,
            names::EVENT_PROVIDERS_LISTENERS_ACTIVE,
            names::EVENT_PROVIDERS_MESSAGES_RECEIVED_TOTAL,
        ] {
            debug_assert_attrs(metric, &attrs);
        }
        Self {
            attrs,
            connected: meter.map(|m| {
                m.u64_gauge(names::EVENT_PROVIDERS_CONNECTED)
                    .with_description(
                        "Whether the event provider is connected (1) or disconnected (0).",
                    )
                    .build()
            }),
            reconnects: meter.map(|m| {
                m.u64_counter(names::EVENT_PROVIDERS_RECONNECTS_TOTAL)
                    .with_description("Successful event provider reconnections.")
                    .with_unit(units::CONNECTIONS)
                    .build()
            }),
            channels: meter.map(|m| {
                m.i64_up_down_counter(names::EVENT_PROVIDERS_CHANNELS_ACTIVE)
                    .with_description("Distinct event channels with at least one listener.")
                    .with_unit(units::CHANNELS)
                    .build()
            }),
            listeners: meter.map(|m| {
                m.i64_up_down_counter(names::EVENT_PROVIDERS_LISTENERS_ACTIVE)
                    .with_description(
                        "Active event listeners, counted once per subscribed channel.",
                    )
                    .with_unit(units::LISTENERS)
                    .build()
            }),
            received: meter.map(|m| {
                m.u64_counter(names::EVENT_PROVIDERS_MESSAGES_RECEIVED_TOTAL)
                    .with_description(
                        "Messages received by the provider before fan-out to listeners.",
                    )
                    .with_unit(units::MESSAGES)
                    .build()
            }),
            dropped: meter.map(|m| {
                m.u64_counter(names::EVENT_PROVIDERS_MESSAGES_DROPPED_TOTAL)
                    .with_description("Messages lost by provider listeners, by reason.")
                    .with_unit(units::MESSAGES)
                    .build()
            }),
            subscribe_duration: meter.map(|m| {
                m.f64_histogram(names::EVENT_PROVIDERS_SUBSCRIBE_DURATION)
                    .with_description("Time spent subscribing to an event provider, by outcome.")
                    .with_unit(units::SECONDS)
                    .build()
            }),
            unsubscribe_duration: meter.map(|m| {
                m.f64_histogram(names::EVENT_PROVIDERS_UNSUBSCRIBE_DURATION)
                    .with_description(
                        "Time spent unsubscribing from an event provider, by outcome.",
                    )
                    .with_unit(units::SECONDS)
                    .build()
            }),
        }
    }

    pub fn set_connected(&self, connected: bool) {
        if let Some(gauge) = &self.connected {
            gauge.record(u64::from(connected), &self.attrs);
        }
    }

    pub fn record_reconnect(&self) {
        if let Some(counter) = &self.reconnects {
            counter.add(1, &self.attrs);
        }
    }

    pub fn add_channels(&self, delta: i64) {
        if let Some(counter) = &self.channels {
            counter.add(delta, &self.attrs);
        }
    }

    pub fn add_listeners(&self, delta: i64) {
        if let Some(counter) = &self.listeners {
            counter.add(delta, &self.attrs);
        }
    }

    pub fn record_message_received(&self) {
        if let Some(counter) = &self.received {
            counter.add(1, &self.attrs);
        }
    }

    pub fn record_messages_dropped(&self, reason: &'static str, count: u64) {
        if let Some(counter) = &self.dropped {
            let attrs = [self.attrs[0].clone(), KeyValue::new(labels::REASON, reason)];
            #[cfg(debug_assertions)]
            debug_assert_attrs(names::EVENT_PROVIDERS_MESSAGES_DROPPED_TOTAL, &attrs);
            counter.add(count, &attrs);
        }
    }

    fn outcome_attrs(&self, succeeded: bool) -> [KeyValue; 2] {
        let outcome = if succeeded { "success" } else { "error" };
        [
            self.attrs[0].clone(),
            KeyValue::new(labels::OUTCOME, outcome),
        ]
    }

    pub fn record_subscribe(&self, duration: Duration, succeeded: bool) {
        if let Some(histogram) = &self.subscribe_duration {
            let attrs = self.outcome_attrs(succeeded);
            #[cfg(debug_assertions)]
            debug_assert_attrs(names::EVENT_PROVIDERS_SUBSCRIBE_DURATION, &attrs);
            histogram.record(duration.as_secs_f64(), &attrs);
        }
    }

    pub fn record_unsubscribe(&self, duration: Duration, succeeded: bool) {
        if let Some(histogram) = &self.unsubscribe_duration {
            let attrs = self.outcome_attrs(succeeded);
            #[cfg(debug_assertions)]
            debug_assert_attrs(names::EVENT_PROVIDERS_UNSUBSCRIBE_DURATION, &attrs);
            histogram.record(duration.as_secs_f64(), &attrs);
        }
    }
}
