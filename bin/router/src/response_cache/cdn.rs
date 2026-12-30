//! Headers for a CDN in front of the router: `Vary`, and a header of tags to purge by.

use std::{collections::BTreeSet, sync::Arc};

use hive_federation_composition::cache;
use http::{HeaderName, HeaderValue};
use tracing::debug;

use crate::{
    config::response_cache::{CdnConfig, CdnProvider},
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
    /// `cdn.vary`, lowercased, each once, joined with ", ".
    vary: Option<HeaderValue>,
    cache_tags: Option<CdnTagHeader>,
}

/// One CDN's header, delimiter and limits.
pub struct CdnTagHeader {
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

impl CdnTagHeader {
    fn from_config(
        config: &crate::config::response_cache::CdnCacheTagsConfig,
    ) -> Result<Self, String> {
        Ok(match config.provider {
            CdnProvider::Cloudflare => Self {
                header: HeaderName::from_static("cache-tag"),
                delimiter: b',',
                max_bytes: 16 * 1024,
                max_tag_len: Some(1024),
                max_tags: None,
                allowed: printable_no_space,
            },
            CdnProvider::Fastly => Self {
                header: HeaderName::from_static("surrogate-key"),
                delimiter: b' ',
                max_bytes: 16 * 1024,
                max_tag_len: Some(1024),
                max_tags: None,
                allowed: printable_no_space,
            },
            CdnProvider::Akamai => Self {
                header: HeaderName::from_static("edge-cache-tag"),
                delimiter: b',',
                max_bytes: 8192,
                max_tag_len: Some(128),
                max_tags: Some(128),
                allowed: akamai_allowed,
            },
            CdnProvider::Custom => {
                let header = config
                    .header
                    .as_deref()
                    .ok_or("cache_tags.header is required with provider: custom")?;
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
                    .ok_or("cache_tags.delimiter is required with provider: custom")?;
                // a letter or digit would split tags, which are made of them
                let delimiter = match *delimiter.as_bytes() {
                    [d @ (b' ' | 0x21..=0x7e)] if !d.is_ascii_alphanumeric() => d,
                    _ => return Err("cache_tags.delimiter must be one space or printable ASCII character, not a letter or digit".into()),
                };
                Self {
                    header,
                    delimiter,
                    max_bytes: config.max_bytes.unwrap_or(8192),
                    max_tag_len: None,
                    max_tags: None,
                    allowed: printable_no_space,
                }
            }
        })
    }

    fn accepts(&self, tag: &str) -> bool {
        !tag.is_empty()
            && self.max_tag_len.is_none_or(|max| tag.len() <= max)
            && tag
                .bytes()
                .all(|byte| byte != self.delimiter && (self.allowed)(byte))
    }

    /// Every tag, each once, coarsest first. `None` when one doesn't fit or the CDN would
    /// reject it: a purge by that tag would miss the CDN's copy.
    fn render<'a>(&self, cdn_tags: impl Iterator<Item = &'a str>) -> Option<String> {
        let mut value = String::new();
        let mut seen = ahash::HashSet::default();
        for tag in cdn_tags {
            if !seen.insert(tag) {
                continue;
            }
            let extra = tag.len() + usize::from(!value.is_empty());
            if value.len() + extra > self.max_bytes
                || self.max_tags.is_some_and(|max| seen.len() > max)
                || !self.accepts(tag)
            {
                return None;
            }
            if !value.is_empty() {
                value.push(self.delimiter as char);
            }
            value.push_str(tag);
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
            let name = HeaderName::from_bytes(name.trim().as_bytes()).map_err(|_| {
                ResponseCacheError::Cdn(format!("invalid header '{name}' in cdn.vary"))
            })?;
            if !vary.contains(&name) {
                vary.push(name);
            }
        }
        let vary = (!vary.is_empty()).then(|| {
            let joined: Vec<&str> = vary.iter().map(HeaderName::as_str).collect();
            HeaderValue::try_from(joined.join(", ")).expect("header names are valid values")
        });
        let cache_tags = config
            .cache_tags
            .enabled
            .then(|| CdnTagHeader::from_config(&config.cache_tags))
            .transpose()
            .map_err(ResponseCacheError::Cdn)?;
        Ok(Self { vary, cache_tags })
    }

    /// Whether requests collect tags for the cache tag header.
    pub fn collects_cdn_tags(&self) -> bool {
        self.cache_tags.is_some()
    }

    /// Runs after `cache_control::finalize`, on query responses. Adds `cdn.vary` to `Vary`,
    /// and the cache tag header when the merged `Cache-Control` lets a shared cache store the
    /// response.
    pub fn apply(
        &self,
        aggregator: &mut ResponseHeaderAggregator,
        cdn_tags: Option<&CdnTags<'_>>,
        metrics: &ResponseCacheMetrics,
        supergraph: &str,
    ) {
        if let Some(vary) = &self.vary {
            let value = match aggregator.entries.get(&http::header::VARY) {
                None => Some(vary.clone()),
                Some((_, values)) => {
                    let mut names = String::new();
                    let existing = values
                        .iter()
                        .filter_map(|value| value.to_str().ok())
                        .flat_map(|value| value.split(','));
                    let ours = vary.to_str().unwrap_or_default().split(',');
                    for name in existing.chain(ours).map(str::trim) {
                        if name.is_empty()
                            || names
                                .split(", ")
                                .any(|known| known.eq_ignore_ascii_case(name))
                        {
                            continue;
                        }
                        if !names.is_empty() {
                            names.push_str(", ");
                        }
                        names.extend(name.chars().map(|c| c.to_ascii_lowercase()));
                    }
                    HeaderValue::try_from(names).ok()
                }
            };
            if let Some(value) = value {
                aggregator.entries.insert(
                    http::header::VARY,
                    (HeaderAggregationStrategy::Last, vec![value]),
                );
            }
        }

        let (Some(format), Some(cdn_tags)) = (&self.cache_tags, cdn_tags) else {
            return;
        };
        if !allows_shared_cache(aggregator) {
            return;
        }
        // a tag left out of the header can't purge the CDN's copy, so the CDN mustn't keep
        // it: a tag that couldn't be built (the router doesn't store that data either), or a
        // tag the CDN rejects or that doesn't fit
        let value = if cdn_tags.incomplete {
            Err(ResponseCacheCdnPrivate::UnbuiltTag)
        } else {
            let subgraphs = cdn_tags.subgraphs.iter().map(|s| cache::subgraph_tag(s));
            let types = cdn_tags
                .types
                .iter()
                .map(|(subgraph, type_name)| cache::type_tag(subgraph, type_name));
            let derived: Vec<String> = subgraphs.chain(types).collect();
            let cache_tags = cdn_tags.cache_tags.iter();
            format
                .render(derived.iter().chain(cache_tags).map(String::as_str))
                .ok_or(ResponseCacheCdnPrivate::HeaderLimit)
        };
        let value = match value {
            Ok(value) => value,
            Err(reason) => {
                debug!(target: targets::CORE, reason = reason.as_str(), "response made private: the CDN header can't list all its tags");
                metrics.record_cdn_private(supergraph, reason);
                make_private(aggregator);
                return;
            }
        };
        if value.is_empty() {
            return;
        }
        if let Ok(value) = HeaderValue::try_from(value) {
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
    if let Ok(value) = HeaderValue::try_from(to_header_value(&cc)) {
        *values = vec![value];
    }
}

/// Collected per request as jobs finish. The sets keep tags sorted and unique.
#[derive(Default, Debug)]
pub struct CdnTags<'exec> {
    subgraphs: BTreeSet<&'exec str>,
    types: BTreeSet<(&'exec str, Arc<str>)>,
    cache_tags: BTreeSet<String>,
    /// Some data's cache tags couldn't be built, so the header can't list them all.
    incomplete: bool,
}

impl<'exec> CdnTags<'exec> {
    /// Every subgraph the request fetched from, cached or not.
    pub fn add_subgraph(&mut self, subgraph_name: &'exec str) {
        self.subgraphs.insert(subgraph_name);
    }

    /// Cached fetches, hits and misses: the entity's type, or the query root type.
    pub fn add_type(&mut self, subgraph_name: &'exec str, type_name: &Arc<str>) {
        self.types.insert((subgraph_name, Arc::clone(type_name)));
    }

    /// Copies only the tags it doesn't have yet.
    pub fn add_cache_tags<'t>(&mut self, tags: impl IntoIterator<Item = &'t str>) {
        for tag in tags {
            if !self.cache_tags.contains(tag) {
                self.cache_tags.insert(tag.to_owned());
            }
        }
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

    fn headers(kind: CdnProvider, vary: &[&str]) -> CdnHeaders {
        CdnHeaders::from_config(&CdnConfig {
            vary: vary.iter().map(|s| s.to_string()).collect(),
            cache_tags: CdnCacheTagsConfig {
                enabled: true,
                provider: kind,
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

    fn cdn_tags() -> CdnTags<'static> {
        let mut cdn_tags = CdnTags::default();
        cdn_tags.add_subgraph("reviews");
        cdn_tags.add_subgraph("products");
        cdn_tags.add_type("products", &"Query".into());
        cdn_tags.add_type("reviews", &"Product".into());
        cdn_tags.add_type("reviews", &"Product".into());
        // spelled like a derived tag, so it's sent once
        cdn_tags.add_cache_tags(["product-1", "subgraph-products"]);
        cdn_tags
    }

    fn header(aggregator: &ResponseHeaderAggregator, name: &str) -> Option<String> {
        aggregator
            .entries
            .get(&HeaderName::from_bytes(name.as_bytes()).unwrap())
            .map(|(_, values)| values[0].to_str().unwrap().to_string())
    }

    /// Each tag once, coarsest first.
    #[test]
    fn tags_coarsest_first() {
        let mut agg = aggregator("public, max-age=60");
        headers(CdnProvider::Cloudflare, &[]).apply(
            &mut agg,
            Some(&cdn_tags()),
            &Default::default(),
            "default",
        );
        assert_eq!(
            header(&agg, "cache-tag").as_deref(),
            Some("subgraph-products,subgraph-reviews,type-products-Query,type-reviews-Product,product-1")
        );

        let mut agg = aggregator("public, max-age=60");
        headers(CdnProvider::Fastly, &[]).apply(
            &mut agg,
            Some(&cdn_tags()),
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
            headers(CdnProvider::Cloudflare, &[]).apply(
                &mut agg,
                Some(&cdn_tags()),
                &Default::default(),
                "default",
            );
            assert!(header(&agg, "cache-tag").is_none(), "{cache_control}");
        }
        let mut agg = ResponseHeaderAggregator::default();
        headers(CdnProvider::Cloudflare, &[]).apply(
            &mut agg,
            Some(&cdn_tags()),
            &Default::default(),
            "default",
        );
        assert!(header(&agg, "cache-tag").is_none());
    }

    /// A response that's already not shared is left as it is.
    #[test]
    fn unbuilt_tags_leave_an_unshared_response_alone() {
        let mut cdn_tags = cdn_tags();
        cdn_tags.mark_incomplete();
        let mut agg = aggregator("no-store, no-cache");
        headers(CdnProvider::Cloudflare, &[]).apply(
            &mut agg,
            Some(&cdn_tags),
            &Default::default(),
            "default",
        );
        assert_eq!(
            header(&agg, "cache-control").as_deref(),
            Some("no-store, no-cache")
        );
    }

    /// A tag the header can't list, or one that couldn't be built, would let a purge by it
    /// miss the CDN's copy.
    #[test]
    fn a_tag_the_header_cant_list_makes_the_response_private() {
        let custom = CdnConfig {
            vary: vec![],
            cache_tags: CdnCacheTagsConfig {
                enabled: true,
                provider: CdnProvider::Custom,
                header: Some("x-tags".into()),
                delimiter: Some(",".into()),
                max_bytes: Some(10),
            },
        };
        let tagged = |tags: Vec<String>| {
            let mut cdn_tags = CdnTags::default();
            cdn_tags.add_subgraph("products");
            cdn_tags.add_cache_tags(tags.iter().map(String::as_str));
            cdn_tags
        };
        let mut unbuilt = cdn_tags();
        unbuilt.mark_incomplete();
        let cases: [(&str, CdnHeaders, &str, CdnTags, &'static str); 5] = [
            (
                "past Akamai's 128 tags",
                headers(CdnProvider::Akamai, &[]),
                "edge-cache-tag",
                tagged((0..128).map(|i| format!("t{i:03}")).collect()),
                "max-age=60",
            ),
            (
                "a character Akamai rejects",
                headers(CdnProvider::Akamai, &[]),
                "edge-cache-tag",
                tagged(vec!["product:1".into()]),
                "max-age=60",
            ),
            (
                "a space, Cloudflare's delimiter is fine but spaces aren't",
                headers(CdnProvider::Cloudflare, &[]),
                "cache-tag",
                tagged(vec!["bad tag".into()]),
                "max-age=60",
            ),
            (
                "past the header's size",
                CdnHeaders::from_config(&custom).unwrap(),
                "x-tags",
                tagged(vec!["aaaa".into(), "bbbbbbbb".into()]),
                "max-age=60",
            ),
            // `public` and `s-maxage` go too
            (
                "a tag that couldn't be built",
                headers(CdnProvider::Cloudflare, &[]),
                "cache-tag",
                unbuilt,
                "public, max-age=60, s-maxage=600",
            ),
        ];
        for (row, cdn, name, cdn_tags, cache_control) in cases {
            let mut agg = aggregator(cache_control);
            cdn.apply(&mut agg, Some(&cdn_tags), &Default::default(), "default");
            assert!(header(&agg, name).is_none(), "{row}");
            assert_eq!(
                header(&agg, "cache-control").as_deref(),
                Some("private, max-age=60"),
                "{row}"
            );
        }
        // all 128 fit
        let mut cdn_tags = CdnTags::default();
        cdn_tags.add_subgraph("products");
        let tags: Vec<String> = (0..127).map(|i| format!("t{i:03}")).collect();
        cdn_tags.add_cache_tags(tags.iter().map(String::as_str));
        let mut agg = aggregator("max-age=60");
        headers(CdnProvider::Akamai, &[]).apply(
            &mut agg,
            Some(&cdn_tags),
            &Default::default(),
            "default",
        );
        let value = header(&agg, "edge-cache-tag").unwrap();
        assert_eq!(value.split(',').count(), 128);
        assert!(value.starts_with("subgraph-products,"));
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
        headers(CdnProvider::Cloudflare, &["accept-language", "X-Tenant"]).apply(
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
                provider: CdnProvider::Custom,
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
