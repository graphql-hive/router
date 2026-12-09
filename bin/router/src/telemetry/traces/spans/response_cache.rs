use tracing::{field::Empty, info_span, Level, Span};

use crate::telemetry::traces::{
    disabled_span, is_level_enabled,
    spans::{attributes, kind::HiveSpanKind, otel_int, TARGET_NAME},
};

/// One response cache lookup: every key of a root or entity fetch, in one store round trip.
pub struct ResponseCacheLookupSpan {
    pub span: Span,
}

impl std::ops::Deref for ResponseCacheLookupSpan {
    type Target = Span;
    fn deref(&self) -> &Self::Target {
        &self.span
    }
}

impl ResponseCacheLookupSpan {
    pub fn new(subgraph_name: &str, fetch_kind: &'static str, keys: usize) -> Self {
        if !is_level_enabled(Level::INFO) {
            return Self {
                span: disabled_span(),
            };
        }
        let kind: &'static str = HiveSpanKind::ResponseCacheLookup.into();
        let span = info_span!(
            target: TARGET_NAME,
            "response_cache.lookup",
            "hive.kind" = kind,
            "otel.kind" = "Internal",
            "hive.graphql.subgraph.name" = subgraph_name,
            "hive.response_cache.fetch_kind" = fetch_kind,
            "hive.response_cache.keys" = otel_int(keys),
            "hive.response_cache.hits" = Empty,
            "hive.response_cache.result" = Empty,
        );
        Self { span }
    }

    /// `hit` when every key hit, `partial_hit`, `miss`, or `bypass` when the client sent
    /// `no-cache`. A store that failed or is paused is a `miss`.
    pub fn record_result(&self, keys: usize, hits: usize, bypass: bool) {
        let result = match hits {
            _ if bypass => "bypass",
            0 => "miss",
            hits if hits == keys => "hit",
            _ => "partial_hit",
        };
        self.span
            .record(attributes::HIVE_RESPONSE_CACHE_HITS, otel_int(hits));
        self.span
            .record(attributes::HIVE_RESPONSE_CACHE_RESULT, result);
    }
}

/// One request to the invalidation endpoint.
pub struct ResponseCacheInvalidationSpan {
    pub span: Span,
}

impl std::ops::Deref for ResponseCacheInvalidationSpan {
    type Target = Span;
    fn deref(&self) -> &Self::Target {
        &self.span
    }
}

impl Default for ResponseCacheInvalidationSpan {
    fn default() -> Self {
        Self::new()
    }
}

impl ResponseCacheInvalidationSpan {
    pub fn new() -> Self {
        if !is_level_enabled(Level::INFO) {
            return Self {
                span: disabled_span(),
            };
        }
        let kind: &'static str = HiveSpanKind::ResponseCacheInvalidation.into();
        let span = info_span!(
            target: TARGET_NAME,
            "response_cache.invalidation",
            "hive.kind" = kind,
            "otel.kind" = "Server",
            "otel.status_code" = Empty,
            "hive.response_cache.invalidation.result" = Empty,
            "hive.response_cache.invalidation.removed" = Empty,
        );
        Self { span }
    }

    /// `removed`, `invalid`, `unauthorized` or `failed`, like the invalidation metric. A
    /// failure marks the span as an error.
    pub fn record_result(&self, result: &'static str) {
        self.span
            .record(attributes::HIVE_RESPONSE_CACHE_INVALIDATION_RESULT, result);
        if result == "failed" {
            self.span.record(attributes::OTEL_STATUS_CODE, "Error");
        }
    }

    pub fn record_removed(&self, count: u64) {
        self.span.record(
            attributes::HIVE_RESPONSE_CACHE_INVALIDATION_REMOVED,
            otel_int(count),
        );
    }
}
