use std::{collections::HashMap, net::SocketAddr, time::Duration};

use human_size::Size;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::primitives::value_or_expression::ValueOrExpression;

/// Caches subgraph responses, so the next request that needs the same data skips the subgraph.
///
/// Root fetches are cached as a whole, entity fetches per entity. A response is only cached
/// when its `Cache-Control` header allows it.
#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ResponseCacheConfig {
    /// Turns response caching on. Off by default.
    #[serde(default)]
    pub enabled: bool,

    /// Honors `no-cache`, `no-store` and `only-if-cached` in the client's `Cache-Control`
    /// request header.
    /// Set to `false` when clients aren't trusted to skip the cache.
    #[serde(default = "default_true")]
    pub client_cache_control: bool,

    /// Settings for every subgraph (`all`), and overrides per subgraph name.
    #[serde(default)]
    pub subgraphs: ResponseCacheSubgraphsConfig,

    /// Where entries are stored.
    #[serde(default)]
    pub storage: ResponseCacheStorageConfig,

    /// An endpoint that removes entries before their TTL ends.
    #[serde(default)]
    pub invalidation: InvalidationConfig,

    /// Headers for a CDN in front of the router.
    #[serde(default)]
    pub cdn: CdnConfig,

    /// Adds `Cache-Status` (RFC 9211) to query responses: `hive-router; hit` when every
    /// cache lookup of the request hit, `hive-router; fwd=uri-miss` when none did, and
    /// `hive-router; fwd=uri-miss; detail=partial` otherwise. Left out when nothing was
    /// looked up. For debugging, off by default.
    #[serde(default)]
    pub debug_header: bool,

    /// Reads entry lifetimes from a `@cacheControl` directive in the supergraph, per type and
    /// per field, on top of the subgraph's `Cache-Control`. `true` reads
    /// `@cacheControl(maxAge:, scope:, inheritMaxAge:)`. Or set the names to read. Off when
    /// left out. A root field, or a field returning an object, interface or union, with no
    /// `maxAge` makes its fetch uncacheable, unless it or its type sets `inheritMaxAge`.
    /// The directive reaches the supergraph only through `@composeDirective`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control_directive: Option<CacheControlDirectiveConfig>,
}

/// `true`, or the directive and argument names to read.
#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, PartialEq)]
#[serde(untagged)]
pub enum CacheControlDirectiveConfig {
    Enabled(bool),
    Names(CacheControlDirectiveNames),
}

impl CacheControlDirectiveConfig {
    /// The names to read, `None` when it's off.
    pub fn names(&self) -> Option<CacheControlDirectiveNames> {
        match self {
            Self::Enabled(false) => None,
            Self::Enabled(true) => Some(CacheControlDirectiveNames {
                scope_argument: Some(default_scope_argument()),
                inherit_max_age_argument: Some(default_inherit_max_age_argument()),
                ..CacheControlDirectiveNames::default()
            }),
            Self::Names(names) => Some(names.clone()),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CacheControlDirectiveNames {
    /// The directive name, without `@`. Defaults to `cacheControl`.
    #[serde(default = "default_directive_name")]
    pub name: String,

    /// The `Int` argument with the lifetime in seconds. Defaults to `maxAge`.
    #[serde(default = "default_max_age_argument")]
    pub max_age_argument: String,

    /// The enum argument where `PRIVATE` makes the entry private, cached per scope id.
    /// Not read when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_argument: Option<String>,

    /// The `Boolean` argument where `true` lets a field without a `maxAge` take its parent's,
    /// instead of making the fetch uncacheable. Not read when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherit_max_age_argument: Option<String>,
}

impl Default for CacheControlDirectiveNames {
    fn default() -> Self {
        Self {
            name: default_directive_name(),
            max_age_argument: default_max_age_argument(),
            scope_argument: None,
            inherit_max_age_argument: None,
        }
    }
}

fn default_directive_name() -> String {
    "cacheControl".into()
}

fn default_max_age_argument() -> String {
    "maxAge".into()
}

fn default_scope_argument() -> String {
    "scope".into()
}

fn default_inherit_max_age_argument() -> String {
    "inheritMaxAge".into()
}

#[derive(Debug, Default, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct CdnConfig {
    /// Client request headers added to `Vary` on every query response, so a CDN keeps one
    /// variant per value. List every client header that `key_headers` depend on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vary: Vec<String>,

    /// A header listing what the response contains, to purge the CDN by.
    #[serde(default)]
    pub cache_tags: CdnCacheTagsConfig,
}

#[derive(Debug, Default, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct CdnCacheTagsConfig {
    #[serde(default)]
    pub enabled: bool,

    /// Picks the header, delimiter and limits. Defaults to `cloudflare`.
    #[serde(default)]
    pub cdn: CdnKind,

    /// `custom` only: the header name. Not one the response needs, like `cache-control`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,

    /// `custom` only: one space or printable ASCII character between labels, not a letter
    /// or digit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delimiter: Option<String>,

    /// `custom` only: the header's largest size. Defaults to `8192`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Default, Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CdnKind {
    #[default]
    Cloudflare,
    Fastly,
    Akamai,
    Custom,
}

impl Default for ResponseCacheConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            client_cache_control: true,
            subgraphs: ResponseCacheSubgraphsConfig::default(),
            storage: ResponseCacheStorageConfig::default(),
            invalidation: InvalidationConfig::default(),
            cdn: CdnConfig::default(),
            debug_header: false,
            cache_control_directive: None,
        }
    }
}

/// `all`, plus one entry per subgraph. A field set on a subgraph replaces the same field
/// from `all`, for that subgraph only.
#[derive(Debug, Default, Deserialize, Serialize, JsonSchema, Clone)]
#[non_exhaustive]
pub struct ResponseCacheSubgraphsConfig {
    #[serde(default)]
    pub all: SubgraphCacheConfig,
    #[serde(flatten)]
    pub subgraphs: HashMap<String, SubgraphCacheConfig>,
}

/// Every field is optional, so an override only replaces what it sets.
#[derive(Debug, Default, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct SubgraphCacheConfig {
    /// Caches this subgraph's responses. Defaults to `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,

    /// The lifetime of a response whose `Cache-Control` has no `max-age` or `s-maxage`, but
    /// opts into caching with `public`, `private`, `must-revalidate`, `proxy-revalidate`,
    /// `stale-if-error` or `stale-while-revalidate`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "humantime_serde::deserialize",
        serialize_with = "humantime_serde::serialize"
    )]
    #[schemars(with = "Option<String>")]
    pub fallback_ttl: Option<Duration>,

    /// An expression returning an id for the context a request belongs to, such as a user.
    /// Private responses are cached under a key that includes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<ScopeConfig>,

    /// Headers of the subgraph request whose values are part of the cache key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_headers: Option<Vec<String>>,

    /// Which invalidation indexes writes update. A kind you never invalidate by is pure cost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indexes: Option<IndexesConfig>,
}

/// Each flag overrides on its own. All on by default.
#[derive(Debug, Default, Deserialize, Serialize, JsonSchema, Clone, Copy)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct IndexesConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subgraph: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "type")]
    pub type_: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_tag: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity: Option<bool>,
    /// Private entries, by scope id, so `kind: scope` drops one user's entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<bool>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct InvalidationConfig {
    /// Starts the endpoint. Off by default.
    #[serde(default)]
    pub enabled: bool,

    /// Its own address, not the router's port. Defaults to `127.0.0.1:4001`.
    #[serde(default = "default_invalidation_listen")]
    #[schemars(with = "String")]
    pub listen: SocketAddr,

    /// Defaults to `/invalidation`.
    #[serde(default = "default_invalidation_path")]
    pub path: String,

    /// Sent in the `Authorization` header, without a `Bearer` prefix. At least 32 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_key: Option<ValueOrExpression<String>>,
}

impl Default for InvalidationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: default_invalidation_listen(),
            path: default_invalidation_path(),
            shared_key: None,
        }
    }
}

fn default_invalidation_listen() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 4001))
}

fn default_invalidation_path() -> String {
    "/invalidation".to_string()
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ScopeConfig {
    /// A VRL expression with `.request.headers` and `.request.jwt.claims`.
    /// It must return a string, anything else counts as no id.
    pub expression: String,
}

#[derive(Debug, Default, Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum StorageKind {
    #[default]
    Memory,
    Redis,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ResponseCacheStorageConfig {
    /// `memory` (default) or `redis`.
    #[serde(default, rename = "type")]
    pub kind: StorageKind,

    /// Entries larger than this aren't stored. Defaults to `1MB`.
    #[serde(default = "default_max_entry_size")]
    #[schemars(with = "String")]
    pub max_entry_size: Size,

    #[serde(default)]
    pub memory: MemoryStorageConfig,

    /// Required when `type` is `redis`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redis: Option<RedisStorageConfig>,
}

impl Default for ResponseCacheStorageConfig {
    fn default() -> Self {
        Self {
            kind: StorageKind::Memory,
            max_entry_size: default_max_entry_size(),
            memory: MemoryStorageConfig::default(),
            redis: None,
        }
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct MemoryStorageConfig {
    /// The total size of the entries. Defaults to `64MB`.
    #[serde(default = "default_max_size")]
    #[schemars(with = "String")]
    pub max_size: Size,
}

impl Default for MemoryStorageConfig {
    fn default() -> Self {
        Self {
            max_size: default_max_size(),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct RedisStorageConfig {
    /// Redis URLs, like `redis://localhost:6379`. One, unless it's a cluster: then the seed
    /// nodes.
    pub urls: Vec<String>,

    /// Goes before every key. Defaults to `hive_response_cache:`.
    #[serde(default = "default_key_prefix")]
    pub key_prefix: String,

    /// Connects to a Redis cluster.
    #[serde(default)]
    pub cluster: bool,

    /// In a cluster, puts each subgraph's entries in one hash slot, so a fetch's keys are read
    /// with one `MGET` instead of a `GET` per key. A busy subgraph's entries then all sit on
    /// one node. Off by default.
    #[serde(default)]
    pub subgraph_hash_tag: bool,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<ValueOrExpression<String>>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<ValueOrExpression<String>>,

    /// Connections in the pool. Defaults to 5.
    #[serde(default = "default_pool_size")]
    pub pool_size: usize,

    /// A read slower than this counts as a miss. Defaults to `150ms`.
    #[serde(
        default = "default_fetch_timeout",
        deserialize_with = "humantime_serde::deserialize",
        serialize_with = "humantime_serde::serialize"
    )]
    #[schemars(with = "String")]
    pub fetch_timeout: Duration,

    /// An invalidation slower than this fails, and the caller can send it again.
    /// Defaults to `1s`.
    #[serde(
        default = "default_invalidate_timeout",
        deserialize_with = "humantime_serde::deserialize",
        serialize_with = "humantime_serde::serialize"
    )]
    #[schemars(with = "String")]
    pub invalidate_timeout: Duration,

    /// A write slower than this is dropped. Under `10s`, defaults to `500ms`.
    #[serde(
        default = "default_insert_timeout",
        deserialize_with = "humantime_serde::deserialize",
        serialize_with = "humantime_serde::serialize"
    )]
    #[schemars(with = "String")]
    pub insert_timeout: Duration,

    /// Fails startup when Redis isn't reachable. Otherwise the cache is skipped until a
    /// connection is made.
    #[serde(default)]
    pub required_to_start: bool,
}

fn default_true() -> bool {
    true
}

fn default_max_entry_size() -> Size {
    "1MB".parse().expect("valid default max_entry_size")
}

fn default_max_size() -> Size {
    "64MB".parse().expect("valid default max_size")
}

fn default_key_prefix() -> String {
    "hive_response_cache:".to_string()
}

fn default_pool_size() -> usize {
    5
}

fn default_fetch_timeout() -> Duration {
    Duration::from_millis(150)
}

fn default_insert_timeout() -> Duration {
    Duration::from_millis(500)
}

fn default_invalidate_timeout() -> Duration {
    Duration::from_secs(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_overrides_and_storage() {
        let config: ResponseCacheConfig = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "subgraphs": {
                "all": { "fallback_ttl": "60s", "scope": { "expression": ".request.jwt.claims.sub" } },
                "accounts": { "enabled": false },
                "products": { "key_headers": ["accept-language"] }
            },
            "storage": { "type": "redis", "redis": { "urls": ["redis://localhost:6379"] } }
        }))
        .unwrap();
        assert!(config.enabled);
        assert_eq!(
            config.subgraphs.all.fallback_ttl,
            Some(Duration::from_secs(60))
        );
        assert_eq!(config.subgraphs.subgraphs["accounts"].enabled, Some(false));
        assert_eq!(config.storage.kind, StorageKind::Redis);
        let redis = config.storage.redis.unwrap();
        assert_eq!(redis.key_prefix, "hive_response_cache:");
        assert_eq!(redis.fetch_timeout, Duration::from_millis(150));
    }
}
