use crate::response_cache::key::FetchKind;
use opentelemetry::{
    metrics::{Counter, Histogram, Meter, UpDownCounter},
    KeyValue,
};

#[cfg(debug_assertions)]
use crate::telemetry::metrics::catalog::debug_assert_attrs;
use crate::telemetry::metrics::catalog::{
    labels, names,
    values::{
        ResponseCacheCdnPrivate, ResponseCacheFetch, ResponseCacheInvalidation,
        ResponseCacheLookup, ResponseCacheOperation, ResponseCacheWrite,
    },
};

#[derive(Clone, Default)]
pub struct ResponseCacheMetrics {
    lookups_total: Option<Counter<u64>>,
    fetches_total: Option<Counter<u64>>,
    writes_total: Option<Counter<u64>>,
    store_duration: Option<Histogram<f64>>,
    cdn_private_total: Option<Counter<u64>>,
    invalidation_duration: Option<Histogram<f64>>,
    invalidation_removed_total: Option<Counter<u64>>,
    paused: Option<UpDownCounter<i64>>,
    memory_evictions_total: Option<Counter<u64>>,
    /// For the memory store's size gauge, which is registered with the store.
    meter: Option<Meter>,
}

impl ResponseCacheMetrics {
    pub fn new(meter: Option<&Meter>) -> Self {
        let Some(meter) = meter else {
            return Self::default();
        };
        Self {
            meter: Some(meter.clone()),
            memory_evictions_total: Some(
                meter
                    .u64_counter(names::RESPONSE_CACHE_MEMORY_EVICTIONS_TOTAL)
                    .with_unit("{entry}")
                    .with_description(
                        "Live entries the memory store dropped to stay under max_size. A \
                         steady rate while the size sits at max_size means max_size is too \
                         small. Expired and invalidated entries aren't counted.",
                    )
                    .build(),
            ),
            lookups_total: Some(
                meter
                    .u64_counter(names::RESPONSE_CACHE_LOOKUPS_TOTAL)
                    .with_unit("{entry}")
                    .with_description(
                        "Response cache lookups, one per root fetch or entity: hit, miss, or \
                         bypass when the client sent no-cache.",
                    )
                    .build(),
            ),
            fetches_total: Some(
                meter
                    .u64_counter(names::RESPONSE_CACHE_FETCHES_TOTAL)
                    .with_unit("{fetch}")
                    .with_description(
                        "Subgraph fetches through the response cache: hit when every lookup \
                         hit, partial_hit when only some entities did, miss, or bypass when the \
                         client sent no-cache.",
                    )
                    .build(),
            ),
            writes_total: Some(
                meter
                    .u64_counter(names::RESPONSE_CACHE_WRITES_TOTAL)
                    .with_unit("{entry}")
                    .with_description(
                        "Entries of fetched subgraph responses, by result: stored, or why \
                         they weren't.",
                    )
                    .build(),
            ),
            store_duration: Some(
                meter
                    .f64_histogram(names::RESPONSE_CACHE_STORE_DURATION)
                    .with_unit("s")
                    .with_description(
                        "Response cache store reads and writes, by result: ok, or error when \
                         it failed or timed out. A read is one batch of keys, a write one batch \
                         of entries.",
                    )
                    .build(),
            ),
            cdn_private_total: Some(
                meter
                    .u64_counter(names::RESPONSE_CACHE_CDN_PRIVATE_TOTAL)
                    .with_unit("{response}")
                    .with_description(
                        "Responses made private for shared caches, by reason: unbuilt_tag when \
                         a cache tag couldn't be built, header_limit when a label breaks the \
                         CDN's rules or limits, vary when a fetch varied on a request header \
                         cdn.vary doesn't list.",
                    )
                    .build(),
            ),
            invalidation_duration: Some(
                meter
                    .f64_histogram(names::RESPONSE_CACHE_INVALIDATION_DURATION)
                    .with_unit("s")
                    .with_description(
                        "Requests to the invalidation endpoint, by result: removed, invalid, \
                         unauthorized or failed.",
                    )
                    .build(),
            ),
            invalidation_removed_total: Some(
                meter
                    .u64_counter(names::RESPONSE_CACHE_INVALIDATION_REMOVED_TOTAL)
                    .with_unit("{entry}")
                    .with_description("Entries the invalidation endpoint removed.")
                    .build(),
            ),
            paused: Some(
                meter
                    .i64_up_down_counter(names::RESPONSE_CACHE_PAUSED)
                    .with_unit("{store}")
                    .with_description(
                        "1 while the Redis store is paused after failures in a row: every \
                         lookup misses and writes are dropped until Redis answers a ping. \
                         0 otherwise. Only reported for the Redis store.",
                    )
                    .build(),
            ),
        }
    }

    /// `attributes` are only built when something is recorded.
    fn add<const N: usize>(
        counter: &Option<Counter<u64>>,
        name: &'static str,
        value: u64,
        attributes: impl FnOnce() -> [KeyValue; N],
    ) {
        let Some(counter) = counter else {
            return;
        };
        if value == 0 {
            return;
        }
        let attributes = &attributes()[..];
        #[cfg(debug_assertions)]
        debug_assert_attrs(name, attributes);
        #[cfg(not(debug_assertions))]
        let _ = name;
        counter.add(value, attributes);
    }

    pub fn record_lookups(
        &self,
        supergraph: &str,
        subgraph: &str,
        fetch_kind: FetchKind,
        result: ResponseCacheLookup,
        count: u64,
    ) {
        Self::add(
            &self.lookups_total,
            names::RESPONSE_CACHE_LOOKUPS_TOTAL,
            count,
            || {
                [
                    KeyValue::new(labels::SUPERGRAPH_NAME, supergraph.to_string()),
                    KeyValue::new(labels::SUBGRAPH_NAME, subgraph.to_string()),
                    KeyValue::new(labels::RESPONSE_CACHE_FETCH_KIND, fetch_kind.as_str()),
                    KeyValue::new(labels::RESULT, result.as_str()),
                ]
            },
        );
    }

    pub fn record_fetch(
        &self,
        supergraph: &str,
        subgraph: &str,
        fetch_kind: FetchKind,
        result: ResponseCacheFetch,
    ) {
        Self::add(
            &self.fetches_total,
            names::RESPONSE_CACHE_FETCHES_TOTAL,
            1,
            || {
                [
                    KeyValue::new(labels::SUPERGRAPH_NAME, supergraph.to_string()),
                    KeyValue::new(labels::SUBGRAPH_NAME, subgraph.to_string()),
                    KeyValue::new(labels::RESPONSE_CACHE_FETCH_KIND, fetch_kind.as_str()),
                    KeyValue::new(labels::RESULT, result.as_str()),
                ]
            },
        );
    }

    pub fn record_writes(
        &self,
        supergraph: &str,
        subgraph: &str,
        result: ResponseCacheWrite,
        count: u64,
    ) {
        Self::add(
            &self.writes_total,
            names::RESPONSE_CACHE_WRITES_TOTAL,
            count,
            || {
                [
                    KeyValue::new(labels::SUPERGRAPH_NAME, supergraph.to_string()),
                    KeyValue::new(labels::SUBGRAPH_NAME, subgraph.to_string()),
                    KeyValue::new(labels::RESULT, result.as_str()),
                ]
            },
        );
    }

    pub fn record_cdn_private(&self, supergraph: &str, reason: ResponseCacheCdnPrivate) {
        Self::add(
            &self.cdn_private_total,
            names::RESPONSE_CACHE_CDN_PRIVATE_TOTAL,
            1,
            || {
                [
                    KeyValue::new(labels::SUPERGRAPH_NAME, supergraph.to_string()),
                    KeyValue::new(labels::RESPONSE_CACHE_REASON, reason.as_str()),
                ]
            },
        );
    }

    pub fn record_invalidation(&self, result: ResponseCacheInvalidation, seconds: f64) {
        let Some(histogram) = &self.invalidation_duration else {
            return;
        };
        let attributes = [KeyValue::new(labels::RESULT, result.as_str())];
        #[cfg(debug_assertions)]
        debug_assert_attrs(names::RESPONSE_CACHE_INVALIDATION_DURATION, &attributes);
        histogram.record(seconds, &attributes);
    }

    pub fn record_invalidation_removed(&self, count: u64) {
        Self::add(
            &self.invalidation_removed_total,
            names::RESPONSE_CACHE_INVALIDATION_REMOVED_TOTAL,
            count,
            || [],
        );
    }

    /// `ok` is false when the operation failed or timed out.
    pub fn record_store_duration(&self, operation: ResponseCacheOperation, ok: bool, seconds: f64) {
        let Some(histogram) = &self.store_duration else {
            return;
        };
        let attributes = [
            KeyValue::new(labels::RESPONSE_CACHE_OPERATION, operation.as_str()),
            KeyValue::new(labels::RESULT, if ok { "ok" } else { "error" }),
        ];
        #[cfg(debug_assertions)]
        debug_assert_attrs(names::RESPONSE_CACHE_STORE_DURATION, &attributes);
        histogram.record(seconds, &attributes);
    }

    pub fn record_memory_eviction(&self) {
        Self::add(
            &self.memory_evictions_total,
            names::RESPONSE_CACHE_MEMORY_EVICTIONS_TOTAL,
            1,
            || [],
        );
    }

    /// Registers the memory store's size gauge, read from `size` on each collection.
    pub fn observe_memory_size(&self, size: impl Fn() -> u64 + Send + Sync + 'static) {
        let Some(meter) = &self.meter else {
            return;
        };
        #[cfg(debug_assertions)]
        debug_assert_attrs(names::RESPONSE_CACHE_MEMORY_SIZE, &[]);
        meter
            .u64_observable_gauge(names::RESPONSE_CACHE_MEMORY_SIZE)
            .with_unit("By")
            .with_description(
                "Bytes the memory store holds, by the weight it charges each entry: its body \
                 plus measured overhead per entry and per tag. Compare with max_size.",
            )
            .with_callback(move |observer| observer.observe(size(), &[]))
            .build();
    }

    /// Reports `0` once, so the series exists before the first pause.
    pub fn init_paused(&self) {
        if let Some(paused) = &self.paused {
            paused.add(0, &[]);
        }
    }

    /// Called once per change: the store paused, or resumed.
    pub fn record_paused(&self, paused: bool) {
        if let Some(gauge) = &self.paused {
            gauge.add(if paused { 1 } else { -1 }, &[]);
        }
    }
}
