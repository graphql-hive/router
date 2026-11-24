//! Headers for a CDN in front of the router: `Vary`, and a header of labels to purge by.

use std::collections::BTreeSet;

use http::{HeaderName, HeaderValue};
use tracing::debug;

use crate::{
    config::response_cache::{CdnConfig, CdnKind},
    executor::headers::{
        cache_control::{parse_values, to_header_value},
        plan::HeaderAggregationStrategy,
        response::ResponseHeaderAggregator,
    },
    telemetry::{
        logging::targets,
        metrics::{
            catalog::values::ResponseCacheCdnPrivate, response_cache_metrics::ResponseCacheMetrics,
        },
    },
};

use super::ResponseCacheError;

/// Built once from config.
pub struct CdnHeaders {
    /// `cdn.vary`, lowercased and deduplicated.
    vary: Vec<HeaderName>,
    cache_tags: Option<CacheTagFormat>,
}

/// One CDN's header, delimiter and limits.
#[derive(Debug, Clone)]
pub struct CacheTagFormat {
    header: HeaderName,
    delimiter: u8,
    max_bytes: usize,
    max_tag_len: Option<usize>,
    max_tags: Option<usize>,
    allowed: fn(u8) -> bool,
}

/// Headers the response needs, or the router writes itself: the cache tag header would
/// replace them.
const RESERVED_HEADERS: &[&str] = &[
    "cache-control",
    "vary",
    "content-type",
    "content-length",
    "transfer-encoding",
    "cache-status",
];

fn printable_no_space(byte: u8) -> bool {
    (0x21..=0x7e).contains(&byte)
}

fn akamai_allowed(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"-_./+~".contains(&byte)
}

impl CacheTagFormat {
    fn from_config(
        config: &crate::config::response_cache::CdnCacheTagsConfig,
    ) -> Result<Self, String> {
        Ok(match config.cdn {
            CdnKind::Cloudflare => Self {
                header: HeaderName::from_static("cache-tag"),
                delimiter: b',',
                max_bytes: 16 * 1024,
                max_tag_len: Some(1024),
                max_tags: None,
                allowed: printable_no_space,
            },
            CdnKind::Fastly => Self {
                header: HeaderName::from_static("surrogate-key"),
                delimiter: b' ',
                max_bytes: 16_384,
                max_tag_len: Some(1024),
                max_tags: None,
                allowed: printable_no_space,
            },
            CdnKind::Akamai => Self {
                header: HeaderName::from_static("edge-cache-tag"),
                delimiter: b',',
                max_bytes: 8192,
                max_tag_len: Some(128),
                max_tags: Some(128),
                allowed: akamai_allowed,
            },
            CdnKind::Custom => {
                let header = config
                    .header
                    .as_deref()
                    .ok_or("cache_tags.header is required with cdn: custom")?;
                let header = HeaderName::from_bytes(header.as_bytes())
                    .map_err(|_| format!("invalid cache_tags.header '{header}'"))?;
                if RESERVED_HEADERS.contains(&header.as_str()) {
                    return Err(format!(
                        "cache_tags.header can't be '{header}', a header the response needs"
                    ));
                }
                let delimiter = config
                    .delimiter
                    .as_deref()
                    .ok_or("cache_tags.delimiter is required with cdn: custom")?;
                // a letter or digit would split labels, which are made of them
                let [delimiter @ (b' ' | 0x21..=0x7e)] = delimiter.as_bytes() else {
                    return Err(
                        "cache_tags.delimiter must be one space or printable ASCII character"
                            .into(),
                    );
                };
                if delimiter.is_ascii_alphanumeric() {
                    return Err("cache_tags.delimiter can't be a letter or digit".into());
                }
                Self {
                    header,
                    delimiter: *delimiter,
                    max_bytes: config.max_bytes.unwrap_or(8192),
                    max_tag_len: None,
                    max_tags: None,
                    allowed: printable_no_space,
                }
            }
        })
    }

    fn accepts(&self, label: &str) -> bool {
        !label.is_empty()
            && self.max_tag_len.is_none_or(|max| label.len() <= max)
            && label
                .bytes()
                .all(|byte| byte != self.delimiter && (self.allowed)(byte))
    }

    /// Every label, each once, coarsest first. `None` when one doesn't fit or the CDN would
    /// reject it: a purge by that label would miss the CDN's copy.
    fn render<'a>(&self, labels: impl Iterator<Item = &'a str>) -> Option<String> {
        let mut value = String::new();
        let mut seen = ahash::HashSet::default();
        for label in labels {
            if !seen.insert(label) {
                continue;
            }
            let extra = label.len() + usize::from(!value.is_empty());
            if value.len() + extra > self.max_bytes
                || self.max_tags.is_some_and(|max| seen.len() > max)
                || !self.accepts(label)
            {
                return None;
            }
            if !value.is_empty() {
                value.push(self.delimiter as char);
            }
            value.push_str(label);
        }
        Some(value)
    }
}

impl CdnHeaders {
    pub fn from_config(config: &CdnConfig) -> Result<Self, ResponseCacheError> {
        let mut vary: Vec<HeaderName> = Vec::new();
        for name in &config.vary {
            if name.trim() == "*" {
                return Err(ResponseCacheError::Cdn(
                    "`*` in cdn.vary would stop every CDN from caching".into(),
                ));
            }
            let name = HeaderName::from_bytes(name.trim().to_ascii_lowercase().as_bytes())
                .map_err(|_| {
                    ResponseCacheError::Cdn(format!("invalid header '{name}' in cdn.vary"))
                })?;
            if !vary.contains(&name) {
                vary.push(name);
            }
        }
        let cache_tags = config
            .cache_tags
            .enabled
            .then(|| CacheTagFormat::from_config(&config.cache_tags))
            .transpose()
            .map_err(ResponseCacheError::Cdn)?;
        Ok(Self { vary, cache_tags })
    }

    /// Whether requests collect labels for the cache tag header.
    pub fn collects_labels(&self) -> bool {
        self.cache_tags.is_some()
    }

    /// Runs after `cache_control::finalize`, on query responses. Adds `cdn.vary` to `Vary`,
    /// and the cache tag header when the merged `Cache-Control` lets a shared cache store the
    /// response.
    pub fn apply(
        &self,
        aggregator: &mut ResponseHeaderAggregator,
        labels: Option<&CdnLabels<'_>>,
        metrics: &ResponseCacheMetrics,
        supergraph: &str,
    ) {
        if !self.vary.is_empty() {
            let mut names: Vec<String> = Vec::new();
            let existing = aggregator
                .entries
                .get(&http::header::VARY)
                .map(|(_, values)| values.as_slice())
                .unwrap_or_default();
            let existing = existing
                .iter()
                .filter_map(|value| value.to_str().ok())
                .flat_map(|value| value.split(','))
                .map(|name| name.trim().to_ascii_lowercase());
            for name in existing.chain(self.vary.iter().map(|name| name.as_str().to_string())) {
                if !name.is_empty() && !names.contains(&name) {
                    names.push(name);
                }
            }
            if let Ok(value) = HeaderValue::from_str(&names.join(", ")) {
                aggregator.entries.insert(
                    http::header::VARY,
                    (HeaderAggregationStrategy::Last, vec![value]),
                );
            }
        }

        let (Some(format), Some(labels)) = (&self.cache_tags, labels) else {
            return;
        };
        if !allows_shared_cache(aggregator) {
            return;
        }
        // a label left out of the header can't purge the CDN's copy, so the CDN mustn't keep
        // it: a tag that couldn't be built (the router doesn't store that data either), or a
        // label the CDN rejects or that doesn't fit
        let value = if labels.incomplete {
            Err(ResponseCacheCdnPrivate::UnbuiltTag)
        } else {
            let subgraphs = labels.subgraphs.iter().map(|s| format!("subgraph-{s}"));
            let types = labels
                .types
                .iter()
                .map(|(subgraph, type_name)| format!("type-{subgraph}-{type_name}"));
            let all: Vec<String> = subgraphs
                .chain(types)
                .chain(labels.cache_tags.iter().cloned())
                .collect();
            format
                .render(all.iter().map(String::as_str))
                .ok_or(ResponseCacheCdnPrivate::HeaderLimit)
        };
        let value = match value {
            Ok(value) => value,
            Err(reason) => {
                debug!(target: targets::CORE, reason = reason.as_str(), "response made private: the CDN header can't list all its labels");
                metrics.record_cdn_private(supergraph, reason);
                make_private(aggregator);
                return;
            }
        };
        if value.is_empty() {
            return;
        }
        if let Ok(value) = HeaderValue::from_str(&value) {
            aggregator.entries.insert(
                format.header.clone(),
                (HeaderAggregationStrategy::Last, vec![value]),
            );
        }
    }
}

/// The merged `Cache-Control` has a lifetime, and no `no-store`, `no-cache` or `private`.
pub fn allows_shared_cache(aggregator: &ResponseHeaderAggregator) -> bool {
    let Some((_, values)) = aggregator.entries.get(&http::header::CACHE_CONTROL) else {
        return false;
    };
    parse_values(values).is_some_and(|cc| {
        !cc.no_store
            && !cc.no_cache
            && !cc.is_private
            && cc
                .s_maxage
                .or(cc.max_age)
                .is_some_and(|lifetime| lifetime > 0)
    })
}

/// Turns the merged `Cache-Control` private, so only the browser keeps the response.
fn make_private(aggregator: &mut ResponseHeaderAggregator) {
    let Some((_, values)) = aggregator.entries.get_mut(&http::header::CACHE_CONTROL) else {
        return;
    };
    let Some(mut cc) = parse_values(values.iter()) else {
        return;
    };
    cc.make_private();
    cc.s_maxage = None;
    if let Ok(value) = HeaderValue::from_str(&to_header_value(&cc)) {
        *values = vec![value];
    }
}

/// Collected per request as jobs finish. The sets keep labels sorted and unique.
#[derive(Default, Debug)]
pub struct CdnLabels<'exec> {
    subgraphs: BTreeSet<&'exec str>,
    types: BTreeSet<(&'exec str, String)>,
    cache_tags: BTreeSet<String>,
    /// Some data's cache tags couldn't be built, so the header can't list them all.
    incomplete: bool,
}

impl<'exec> CdnLabels<'exec> {
    /// Every subgraph the request fetched from, cached or not.
    pub fn add_subgraph(&mut self, subgraph_name: &'exec str) {
        self.subgraphs.insert(subgraph_name);
    }

    /// Cached fetches, hits and misses: the entity's type, or the query root type.
    pub fn add_type(&mut self, subgraph_name: &'exec str, type_name: &str) {
        self.types.insert((subgraph_name, type_name.to_string()));
    }

    pub fn add_cache_tags(&mut self, tags: impl IntoIterator<Item = String>) {
        self.cache_tags.extend(tags);
    }

    /// The cache tags of some data couldn't be built. The response then isn't left to a
    /// shared cache.
    pub fn mark_incomplete(&mut self) {
        self.incomplete = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::response_cache::CdnCacheTagsConfig;

    fn headers(kind: CdnKind, vary: &[&str]) -> CdnHeaders {
        CdnHeaders::from_config(&CdnConfig {
            vary: vary.iter().map(|s| s.to_string()).collect(),
            cache_tags: CdnCacheTagsConfig {
                enabled: true,
                cdn: kind,
                ..Default::default()
            },
        })
        .unwrap()
    }

    fn aggregator(cache_control: &'static str) -> ResponseHeaderAggregator {
        let mut aggregator = ResponseHeaderAggregator::default();
        aggregator.entries.insert(
            http::header::CACHE_CONTROL,
            (
                HeaderAggregationStrategy::Last,
                vec![HeaderValue::from_static(cache_control)],
            ),
        );
        aggregator
    }

    fn labels() -> CdnLabels<'static> {
        let mut labels = CdnLabels::default();
        labels.add_subgraph("reviews");
        labels.add_subgraph("products");
        labels.add_type("products", "Query");
        labels.add_type("reviews", "Product");
        labels.add_type("reviews", "Product");
        labels.add_cache_tags(["product-1".to_string()]);
        labels
    }

    fn header(aggregator: &ResponseHeaderAggregator, name: &str) -> Option<String> {
        aggregator
            .entries
            .get(&HeaderName::from_bytes(name.as_bytes()).unwrap())
            .map(|(_, values)| values[0].to_str().unwrap().to_string())
    }

    #[test]
    fn labels_coarsest_first() {
        let mut agg = aggregator("public, max-age=60");
        headers(CdnKind::Cloudflare, &[]).apply(
            &mut agg,
            Some(&labels()),
            &Default::default(),
            "default",
        );
        assert_eq!(
            header(&agg, "cache-tag").as_deref(),
            Some("subgraph-products,subgraph-reviews,type-products-Query,type-reviews-Product,product-1")
        );

        let mut agg = aggregator("public, max-age=60");
        headers(CdnKind::Fastly, &[]).apply(
            &mut agg,
            Some(&labels()),
            &Default::default(),
            "default",
        );
        assert_eq!(
            header(&agg, "surrogate-key").as_deref(),
            Some("subgraph-products subgraph-reviews type-products-Query type-reviews-Product product-1")
        );
    }

    #[test]
    fn only_shared_cacheable_responses_get_tags() {
        for cache_control in [
            "private, max-age=60",
            "no-store, no-cache",
            "public",
            "max-age=0",
        ] {
            let mut agg = aggregator(cache_control);
            headers(CdnKind::Cloudflare, &[]).apply(
                &mut agg,
                Some(&labels()),
                &Default::default(),
                "default",
            );
            assert!(header(&agg, "cache-tag").is_none(), "{cache_control}");
        }
        let mut agg = ResponseHeaderAggregator::default();
        headers(CdnKind::Cloudflare, &[]).apply(
            &mut agg,
            Some(&labels()),
            &Default::default(),
            "default",
        );
        assert!(header(&agg, "cache-tag").is_none());
    }

    #[test]
    fn unbuilt_tags_make_the_response_private() {
        let mut labels = labels();
        labels.mark_incomplete();
        let mut agg = aggregator("public, max-age=60, s-maxage=600");
        headers(CdnKind::Cloudflare, &[]).apply(
            &mut agg,
            Some(&labels),
            &Default::default(),
            "default",
        );
        assert!(header(&agg, "cache-tag").is_none());
        assert_eq!(
            header(&agg, "cache-control").as_deref(),
            Some("private, max-age=60")
        );
        // already not shared, left as it is
        let mut agg = aggregator("no-store, no-cache");
        headers(CdnKind::Cloudflare, &[]).apply(
            &mut agg,
            Some(&labels),
            &Default::default(),
            "default",
        );
        assert_eq!(
            header(&agg, "cache-control").as_deref(),
            Some("no-store, no-cache")
        );
    }

    /// A label the header can't list would let a purge by it miss the CDN's copy.
    #[test]
    fn a_label_the_header_cant_list_makes_the_response_private() {
        let custom = CdnConfig {
            vary: vec![],
            cache_tags: CdnCacheTagsConfig {
                enabled: true,
                cdn: CdnKind::Custom,
                header: Some("x-tags".into()),
                delimiter: Some(",".into()),
                max_bytes: Some(10),
            },
        };
        let cases: [(CdnHeaders, &str, Vec<String>); 4] = [
            // past Akamai's 128 labels
            (
                headers(CdnKind::Akamai, &[]),
                "edge-cache-tag",
                (0..128).map(|i| format!("t{i:03}")).collect(),
            ),
            // a character Akamai rejects
            (
                headers(CdnKind::Akamai, &[]),
                "edge-cache-tag",
                vec!["product:1".into()],
            ),
            // a space, Cloudflare's delimiter is fine but spaces aren't
            (
                headers(CdnKind::Cloudflare, &[]),
                "cache-tag",
                vec!["bad tag".into()],
            ),
            // past the header's size
            (
                CdnHeaders::from_config(&custom).unwrap(),
                "x-tags",
                vec!["aaaa".into(), "bbbbbbbb".into()],
            ),
        ];
        for (cdn, name, tags) in cases {
            let mut labels = CdnLabels::default();
            labels.add_subgraph("products");
            labels.add_cache_tags(tags);
            let mut agg = aggregator("max-age=60");
            cdn.apply(&mut agg, Some(&labels), &Default::default(), "default");
            assert!(header(&agg, name).is_none(), "{name}");
            assert_eq!(
                header(&agg, "cache-control").as_deref(),
                Some("private, max-age=60"),
                "{name}"
            );
        }
        // all 128 fit
        let mut labels = CdnLabels::default();
        labels.add_subgraph("products");
        labels.add_cache_tags((0..127).map(|i| format!("t{i:03}")));
        let mut agg = aggregator("max-age=60");
        headers(CdnKind::Akamai, &[]).apply(
            &mut agg,
            Some(&labels),
            &Default::default(),
            "default",
        );
        let value = header(&agg, "edge-cache-tag").unwrap();
        assert_eq!(value.split(',').count(), 128);
        assert!(value.starts_with("subgraph-products,"));
    }

    #[test]
    fn a_tag_spelled_like_a_derived_label_is_sent_once() {
        let mut labels = CdnLabels::default();
        labels.add_subgraph("products");
        labels.add_cache_tags(["subgraph-products".to_string()]);
        let mut agg = aggregator("max-age=60");
        headers(CdnKind::Cloudflare, &[]).apply(
            &mut agg,
            Some(&labels),
            &Default::default(),
            "default",
        );
        assert_eq!(
            header(&agg, "cache-tag").as_deref(),
            Some("subgraph-products")
        );
    }

    #[test]
    fn vary_is_merged_and_deduplicated() {
        let mut agg = aggregator("max-age=60");
        agg.entries.insert(
            http::header::VARY,
            (
                HeaderAggregationStrategy::Append,
                vec![HeaderValue::from_static("Accept-Language, origin")],
            ),
        );
        headers(CdnKind::Cloudflare, &["accept-language", "X-Tenant"]).apply(
            &mut agg,
            None,
            &Default::default(),
            "default",
        );
        assert_eq!(
            header(&agg, "vary").as_deref(),
            Some("accept-language, origin, x-tenant")
        );
    }

    #[test]
    fn invalid_config_fails() {
        let config = |vary: &str| CdnConfig {
            vary: vec![vary.to_string()],
            cache_tags: Default::default(),
        };
        assert!(CdnHeaders::from_config(&config("*")).is_err());
        assert!(CdnHeaders::from_config(&config("bad header")).is_err());
        let custom = |header: &str, delimiter: Option<&str>| CdnConfig {
            vary: vec![],
            cache_tags: CdnCacheTagsConfig {
                enabled: true,
                cdn: CdnKind::Custom,
                header: Some(header.into()),
                delimiter: delimiter.map(String::from),
                max_bytes: None,
            },
        };
        assert!(CdnHeaders::from_config(&custom("x-tags", None)).is_err());
        assert!(CdnHeaders::from_config(&custom("x-tags", Some(" "))).is_ok());
        assert!(CdnHeaders::from_config(&custom("x-tags", Some("|"))).is_ok());
        for delimiter in ["\n", "a", "7", ",,", "é"] {
            assert!(
                CdnHeaders::from_config(&custom("x-tags", Some(delimiter))).is_err(),
                "{delimiter:?}"
            );
        }
        for header in ["Cache-Control", "vary", "Cache-Status"] {
            assert!(
                CdnHeaders::from_config(&custom(header, Some(","))).is_err(),
                "{header}"
            );
        }
    }
}
