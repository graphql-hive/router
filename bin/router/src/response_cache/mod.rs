//! Caches subgraph responses: root fetches as a whole, entity fetches per entity.

pub mod cdn;
pub mod decision;
pub mod errors;
pub mod explain;
pub mod invalidation;
pub mod key;
pub mod lifetimes;
mod operation;
pub mod policy;
pub mod schema_hash;
pub mod store;
pub mod supergraph;
pub mod tags;

use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock, PoisonError,
    },
    time::Instant,
};

use ahash::HashMap as AHashMap;
use bytes::{BufMut, Bytes, BytesMut};
use http::{HeaderMap, HeaderValue, StatusCode};
use ntex::http::HeaderMap as NtexHeaderMap;
use smallvec::SmallVec;
use tracing::{debug, warn, Instrument};

use self::decision::{Lifetime, StoreDecision, StoreInput};
use crate::{
    config::response_cache::{ResponseCacheConfig, StorageKind},
    executor::{
        execution::client_request_details::ClientRequestDetails,
        headers::plan::HeaderAggregationStrategy,
        introspection::schema::SchemaMetadata,
        response::{
            graphql_error::GraphQLError, subgraph_response::SubgraphResponse, value::Value,
        },
    },
    query_planner::{
        ast::operation::SubgraphFetchOperation,
        planner::plan_nodes::{CustomScalarPaths, OperationDigest},
        state::supergraph_state::OperationKind,
    },
    telemetry::{
        logging::targets,
        metrics::{
            catalog::values::{
                ResponseCacheFetch, ResponseCacheLookup, ResponseCacheOperation, ResponseCacheWrite,
            },
            response_cache_metrics::ResponseCacheMetrics,
        },
        traces::spans::response_cache::ResponseCacheLookupSpan,
    },
    vrl::expressions::{ExecutableProgram, ExpressionCompileError, VrlProgram, VrlValue},
};

use self::{
    key::{variant_digest, CacheKeyPair, FetchKind, ScopeId, VaryNames},
    lifetimes::{CacheControlHints, FetchHints, Hint, HintSummary},
    policy::{IndexSet, PolicyScope, SubgraphPolicies, SubgraphPolicy},
    store::{
        now_millis, CacheStore, CacheTags, CachedEntry, EntryMeta, LookupKey, MemoryStore,
        NewEntry, RedisStore, Stored, VaryRecord, MAX_WRITE_AGE_MS,
    },
    tags::{RootTagPlan, Tag, UnmatchedTags},
};

/// Where a plan's fetch node keeps its [`FetchCachePlans`]. Filled the first time the fetch
/// goes through the cache, so plans the cache never sees only pay for the empty slot.
#[derive(Debug, Clone, Default)]
pub struct FetchCacheSlot(OnceLock<Arc<FetchCachePlans>>);

impl FetchCacheSlot {
    pub fn get(&self, operation: &SubgraphFetchOperation) -> &Arc<FetchCachePlans> {
        self.0.get_or_init(|| {
            Arc::new(FetchCachePlans {
                digest: OperationDigest::of(&operation.document_str),
                tag_plan: OnceLock::new(),
                hints: OnceLock::new(),
            })
        })
    }
}

/// What the response cache works out from a fetch's operation, kept with the plan.
#[derive(Debug)]
pub struct FetchCachePlans {
    /// blake3 of the operation text, part of every key.
    pub digest: OperationDigest,
    /// The root tag plan, compiled the first time it's needed. `None` when the operation
    /// doesn't parse.
    pub tag_plan: OnceLock<Option<RootTagPlan>>,
    hints: OnceLock<FetchHints>,
}

/// Startup errors only. Failures at request time never fail a request.
#[derive(Debug, thiserror::Error)]
pub enum ResponseCacheError {
    #[error("failed to compile the response_cache scope of '{subgraph}': {error}")]
    ScopeCompile {
        subgraph: String,
        error: Box<ExpressionCompileError>,
    },
    #[error("invalid header name in response_cache key_headers: '{0}'")]
    InvalidKeyHeader(String),
    #[error("response_cache storage: {0}")]
    Store(String),
    #[error("response_cache.invalidation: {0}")]
    Invalidation(String),
    #[error("response_cache.cdn: {0}")]
    Cdn(String),
}

/// One per router, built from config at startup.
pub struct ResponseCache {
    policies: SubgraphPolicies,
    all_scope: Option<Box<VrlProgram>>,
    store: Arc<CacheStore>,
    client_cache_control_header: bool,
    max_entry_size: usize,
    /// Unix seconds of the last store failure warning, so they're logged at most once a second.
    last_warning: AtomicU64,
    metrics: ResponseCacheMetrics,
    cdn: cdn::CdnHeaders,
    cache_status_header: bool,
    allow_explain: bool,
    /// Writes spawned and not done yet, for tests to wait on.
    #[cfg(feature = "testing")]
    pending_writes: Arc<std::sync::atomic::AtomicUsize>,
}

/// Counts a spawned write until it's dropped.
#[cfg(feature = "testing")]
struct PendingWrite(Arc<std::sync::atomic::AtomicUsize>);

#[cfg(feature = "testing")]
impl PendingWrite {
    fn start(pending: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
        pending.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(pending))
    }
}

#[cfg(feature = "testing")]
impl Drop for PendingWrite {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// One `_entities` field of a response, for [`RequestCache::store_entities`].
pub struct EntitiesResponse<'a> {
    /// The field's name in the response.
    pub alias: &'a str,
    /// Each entity's keys, `None` for one that isn't cached.
    pub keys: &'a [Option<CacheKeyPair>],
    /// The errors of this field.
    pub errors: Option<&'a [GraphQLError]>,
    pub entities: &'a [Value<'a>],
    /// Each entity's tags, from the miss.
    pub tags: Vec<Result<Vec<Tag>, UnmatchedTags>>,
    /// The subgraph request's headers after propagation, from the miss.
    pub headers: &'a HeaderMap,
}

/// What an `_entities` field without an alias is called in the response.
pub const ENTITIES: &str = "_entities";

static CACHE_STATUS_HEADER: http::HeaderName = http::HeaderName::from_static("cache-status");

impl ResponseCache {
    /// `None` when `enabled: false`. Compiles every scope expression and connects the store.
    pub async fn from_config(
        config: &ResponseCacheConfig,
        metrics: ResponseCacheMetrics,
    ) -> Result<Option<Arc<Self>>, ResponseCacheError> {
        if !config.enabled {
            return Ok(None);
        }
        let (policies, all_scope) =
            SubgraphPolicies::from_config(&config.subgraphs, config.invalidation.enabled)?;
        let store = match config.storage.kind {
            StorageKind::Memory => CacheStore::Memory(MemoryStore::new(
                config.storage.memory.max_size.to_bytes(),
                metrics.clone(),
            )),
            StorageKind::Redis => {
                let redis = config.storage.redis.as_ref().ok_or_else(|| {
                    ResponseCacheError::Store(
                        "type is redis, but the redis section is missing".into(),
                    )
                })?;
                CacheStore::Redis(
                    RedisStore::connect(redis, metrics.clone())
                        .await
                        .map_err(ResponseCacheError::Store)?,
                )
            }
        };
        let cdn = cdn::CdnHeaders::from_config(&config.cdn)?;
        let store = Arc::new(store);
        if config.invalidation.enabled {
            store.spawn_cleanup();
        }
        Ok(Some(Arc::new(Self {
            policies,
            all_scope,
            store,
            client_cache_control_header: config.client_cache_control_header,
            max_entry_size: config.storage.max_entry_size.to_bytes() as usize,
            last_warning: AtomicU64::new(0),
            metrics,
            cdn,
            cache_status_header: config.cache_status_header,
            allow_explain: config.allow_explain,
            #[cfg(feature = "testing")]
            pending_writes: Default::default(),
        })))
    }

    /// How many writes are still running. A request spawns its writes before it responds.
    #[cfg(feature = "testing")]
    pub fn pending_writes(&self) -> usize {
        self.pending_writes.load(Ordering::SeqCst)
    }

    pub fn store(&self) -> &CacheStore {
        &self.store
    }

    /// The indexes a subgraph's writes update. None when invalidation is off.
    pub fn indexes(&self, subgraph_name: &str) -> IndexSet {
        self.policies.get(subgraph_name).indexes
    }
}

/// The response cache, with what it needs from the supergraph a request runs on.
#[derive(Clone)]
pub struct SupergraphCache {
    pub cache: Arc<ResponseCache>,
    /// The supergraph's `@cacheControl` hints, when it links the cache control spec.
    pub hints: Option<Arc<CacheControlHints>>,
    /// For the metrics' `supergraph.name`.
    pub supergraph_name: Arc<str>,
}

impl SupergraphCache {
    /// `None` for mutations and subscriptions: they never read or write the cache.
    pub fn for_request<'r>(
        &'r self,
        client_request: &'r ClientRequestDetails<'r>,
        operation_kind: &OperationKind,
    ) -> Option<RequestCache<'r>> {
        if !operation_kind.is_query() {
            return None;
        }
        let cache = &self.cache;
        Some(RequestCache {
            cache,
            supergraph: &self.supergraph_name,
            client_request,
            hints: self.hints.as_deref(),
            directives: ClientDirectives::from_client_headers(
                &client_request.headers,
                cache.client_cache_control_header,
            ),
            all_scope: OnceLock::new(),
            own_scopes: Mutex::new(Vec::new()),
            lookup_started: now_millis(),
            lookups: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            unsatisfied: AtomicBool::new(false),
            explanation: (cache.allow_explain && explain::requested(&client_request.headers))
                .then(Default::default),
            records: Default::default(),
            varied: Default::default(),
        })
    }
}

/// Logs a store failure, at most once a second. `store.duration` counts it.
fn store_failure(
    last_warning: &AtomicU64,
    backend: &str,
    operation: ResponseCacheOperation,
    subgraph_name: &str,
    error: &store::StoreError,
) {
    let now = now_millis() / 1000;
    let last = last_warning.load(Ordering::Relaxed);
    if now > last
        && last_warning
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        warn!(
            target: targets::CORE,
            backend,
            operation = operation.as_str(),
            subgraph = subgraph_name,
            %error,
            "response cache store failed"
        );
    }
}

/// The client's `Cache-Control` request directives.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClientDirectives {
    /// `no-cache`: the cache isn't read, responses are still stored.
    pub skip_read: bool,
    /// `no-store`: nothing is stored, the cache can still answer.
    pub skip_write: bool,
    /// `only-if-cached`: no subgraph is called, a fetch the cache can't answer fails.
    pub only_if_cached: bool,
}

impl ClientDirectives {
    /// A token search across every `Cache-Control` value. No strict parsing: an unknown
    /// directive like `max-stale` must not turn into a bypass.
    pub fn from_client_headers(headers: &NtexHeaderMap, enabled: bool) -> Self {
        let mut directives = Self::default();
        if !enabled {
            return directives;
        }
        for value in headers.get_all(ntex::http::header::CACHE_CONTROL) {
            let Ok(value) = value.to_str() else {
                continue;
            };
            for token in value.split(',') {
                let name = token.split('=').next().unwrap_or_default().trim();
                if name.eq_ignore_ascii_case("no-cache") {
                    directives.skip_read = true;
                } else if name.eq_ignore_ascii_case("no-store") {
                    directives.skip_write = true;
                } else if name.eq_ignore_ascii_case("only-if-cached") {
                    directives.only_if_cached = true;
                }
            }
        }
        directives
    }
}

/// What a root fetch needs to store its response. Set on a miss before it's sent.
pub struct RootMiss {
    pub key: CacheKeyPair,
    pub plans: Arc<FetchCachePlans>,
    /// Credentials in the subgraph request (`Authorization`, `Proxy-Authorization`, `Cookie`), or forwarded JWT claims.
    pub had_credentials: bool,
    /// The subgraph request's headers after propagation, for a response that varies on them.
    pub headers: Arc<HeaderMap>,
}

/// What an entity fetch needs to store its response. Set on a miss before it's sent.
pub struct EntityMiss {
    /// One per entity in the response, in order. `None` for an entity that can't be keyed,
    /// which is never stored.
    pub keys: Vec<Option<CacheKeyPair>>,
    /// The fetch's plans, for its hints.
    pub plans: Arc<FetchCachePlans>,
    /// Credentials in the subgraph request (`Authorization`, `Proxy-Authorization`, `Cookie`), or forwarded JWT claims.
    pub had_credentials: bool,
    /// Each entity's tags, in response order, known before the fetch. `Err` when a
    /// `@cacheTag` can't be built, so the entity isn't stored.
    pub tags: Vec<Result<Vec<Tag>, UnmatchedTags>>,
    /// The subgraph request's headers after propagation, for a response that varies on them.
    pub headers: Arc<HeaderMap>,
}

/// The cache, for one request.
pub struct RequestCache<'r> {
    /// An `Arc`, so a write's task holds one handle to everything it needs.
    cache: &'r Arc<ResponseCache>,
    /// The supergraph's name, for the metrics.
    supergraph: &'r Arc<str>,
    client_request: &'r ClientRequestDetails<'r>,
    /// The supergraph's `@cacheControl` hints, `None` when it doesn't link the spec.
    hints: Option<&'r CacheControlHints>,
    directives: ClientDirectives,
    /// The `all` scope, filled on first use.
    all_scope: OnceLock<Option<ScopeId>>,
    /// Subgraphs' own scopes, filled on first use, keyed by the program's address. A request
    /// touches few subgraphs, so a scan beats a map.
    own_scopes: Mutex<Vec<(usize, Option<ScopeId>)>>,
    /// Unix millis when the request started, before any lookup. A write is dropped when one
    /// of its tags was invalidated after this.
    lookup_started: u64,
    /// Keys looked up and found, for the `Cache-Status` header.
    lookups: AtomicU64,
    hits: AtomicU64,
    /// An `only-if-cached` request had a fetch the cache couldn't answer.
    unsatisfied: AtomicBool,
    /// Set when the client asked for it, and may.
    explanation: Option<explain::Explanation>,
    /// The records lookups found, by the digest they're under, so a write of the key keeps
    /// their name sets.
    records: Mutex<AHashMap<[u8; 32], Arc<VaryRecord>>>,
    /// The request headers the fetches' responses varied on, for shared caches.
    varied: Mutex<cdn::Varied>,
}

impl<'r> RequestCache<'r> {
    pub fn collects_cdn_tags(&self) -> bool {
        self.cache.cdn.collects_cdn_tags()
    }

    /// Adds `Vary`, the CDN cache tag header and the `Cache-Status` header, and keeps a
    /// response that varies on headers `cdn.vary` doesn't list from shared caches. Runs after
    /// the `Cache-Control` merge.
    pub fn apply_headers(
        &self,
        aggregator: &mut crate::executor::headers::response::ResponseHeaderAggregator,
        cdn_tags: Option<&cdn::CdnTags<'_>>,
    ) {
        let varied = self.varied.lock().unwrap_or_else(PoisonError::into_inner);
        let unlisted = self.cache.cdn.apply(
            aggregator,
            cdn_tags,
            &varied,
            &self.cache.metrics,
            self.supergraph,
        );
        if let Some(explanation) = self.explanation.as_ref().filter(|_| !unlisted.is_empty()) {
            explanation.made_private(&unlisted);
        }
        if self.cache.cache_status_header {
            if let Some(status) = self.debug_status() {
                aggregator.entries.insert(
                    CACHE_STATUS_HEADER.clone(),
                    (
                        HeaderAggregationStrategy::Last,
                        vec![HeaderValue::from_static(status)],
                    ),
                );
            }
        }
    }

    /// Says how the request's cache lookups went, when `cache_status_header` is on. The
    /// standard `Cache-Status` (RFC 9211), so a CDN in front adds its own entry after ours.
    /// The `Cache-Status` entry over every lookup so far: `hit` when all hit, `fwd=uri-miss`
    /// when none did, and `detail=partial` on it when some did. `None` before the first.
    fn debug_status(&self) -> Option<&'static str> {
        let lookups = self.lookups.load(Ordering::Relaxed);
        let hits = self.hits.load(Ordering::Relaxed);
        match (lookups, hits) {
            (0, _) => None,
            (_, 0) => Some("hive-router; fwd=uri-miss"),
            _ if hits == lookups => Some("hive-router; hit"),
            _ => Some("hive-router; fwd=uri-miss; detail=partial"),
        }
    }

    /// Tags for the CDN cache tag header, when it's on.
    pub fn cdn_tags<'exec>(&self) -> Option<cdn::CdnTags<'exec>> {
        self.cache.cdn.collects_cdn_tags().then(Default::default)
    }

    /// `None` when caching is off for this subgraph.
    pub fn policy(&self, subgraph_name: &str) -> Option<&'r SubgraphPolicy> {
        let policy = self.cache.policies.get(subgraph_name);
        policy.enabled.then_some(policy)
    }

    /// Under `only-if-cached`, a fetch about to go to a subgraph is refused instead, and the
    /// response becomes a 504. True when it's refused.
    pub fn refuse_fetch(&self) -> bool {
        if self.directives.only_if_cached {
            self.unsatisfied.store(true, Ordering::Relaxed);
        }
        self.directives.only_if_cached
    }

    /// An `only-if-cached` request with a fetch the cache couldn't answer.
    pub fn unsatisfied(&self) -> bool {
        self.unsatisfied.load(Ordering::Relaxed)
    }

    /// The request's scope id for this subgraph. `None` without a scope, or when the
    /// expression returns nothing or a non-string.
    pub fn scope_id(&self, policy: &SubgraphPolicy) -> Option<ScopeId> {
        match &policy.scope {
            PolicyScope::None => None,
            PolicyScope::All => *self.all_scope.get_or_init(|| {
                self.cache
                    .all_scope
                    .as_deref()
                    .and_then(|program| self.evaluate_scope(program))
            }),
            PolicyScope::Own(program) => {
                // each subgraph's program is boxed once at startup, so its address is its id
                let id = &**program as *const VrlProgram as usize;
                let mut scopes = self
                    .own_scopes
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some((_, scope)) = scopes.iter().find(|(known, _)| *known == id) {
                    return *scope;
                }
                let scope = self.evaluate_scope(program);
                scopes.push((id, scope));
                scope
            }
        }
    }

    fn evaluate_scope(&self, program: &VrlProgram) -> Option<ScopeId> {
        let context = VrlValue::Object(BTreeMap::from([(
            "request".into(),
            VrlValue::from(self.client_request),
        )]));
        match program.execute(context) {
            Ok(VrlValue::Bytes(id)) => ScopeId::new(&id),
            Ok(VrlValue::Null) => None,
            Ok(other) => {
                warn!(
                    target: targets::CORE,
                    kind = other.kind_str(),
                    "response cache scope expression must return a string, treating it as no id"
                );
                None
            }
            Err(error) => {
                warn!(target: targets::CORE, %error, "response cache scope expression failed, treating it as no id");
                None
            }
        }
    }

    /// Reads every key in one round trip. For each pair, the entry that counts as a hit: the
    /// scoped one when both exist. A key whose responses vary on request headers holds a
    /// record of which ones, so a second round trip reads the variants of every such key for
    /// `headers`, the subgraph request's after propagation. Everything is a miss on a store
    /// failure, or when the client sent `no-cache`. The caller counts hits with
    /// [`Self::record_hits`] once it knows which entries it used.
    pub async fn lookup(
        &self,
        subgraph_name: &str,
        keys: &[&CacheKeyPair],
        headers: &HeaderMap,
    ) -> Vec<Option<Arc<CachedEntry>>> {
        if keys.is_empty() {
            return Vec::new();
        }
        let kind = keys[0].kind;
        let span = ResponseCacheLookupSpan::new(subgraph_name, kind, keys.len());
        let entries = self
            .lookup_inner(subgraph_name, kind, keys, headers)
            .instrument(span.span.clone())
            .await;
        let hits = entries.iter().filter(|entry| entry.is_some()).count();
        span.record_result(keys.len(), hits, self.directives.skip_read);
        let mut varied = self.varied.lock().unwrap_or_else(PoisonError::into_inner);
        for entry in entries.iter().flatten() {
            varied.add(&entry.meta.vary);
        }
        entries
    }

    /// Reads `lookup` in one round trip. `None` for each key on a store failure.
    async fn get_many(
        &self,
        subgraph_name: &str,
        lookup: &[LookupKey<'_>],
    ) -> Option<Vec<Option<Stored>>> {
        let started = Instant::now();
        let found = self.cache.store.get_many(subgraph_name, lookup).await;
        self.cache.metrics.record_store_duration(
            ResponseCacheOperation::Read,
            found.is_ok(),
            started.elapsed().as_secs_f64(),
        );
        match found {
            Ok(found) => Some(found),
            Err(error) => {
                store_failure(
                    &self.cache.last_warning,
                    self.cache.store.backend(),
                    ResponseCacheOperation::Read,
                    subgraph_name,
                    &error,
                );
                None
            }
        }
    }

    async fn lookup_inner(
        &self,
        subgraph_name: &str,
        kind: FetchKind,
        keys: &[&CacheKeyPair],
        headers: &HeaderMap,
    ) -> Vec<Option<Arc<CachedEntry>>> {
        self.lookups.fetch_add(keys.len() as u64, Ordering::Relaxed);
        if self.directives.skip_read {
            self.cache.metrics.record_lookups(
                self.supergraph,
                subgraph_name,
                kind,
                ResponseCacheLookup::Bypass,
                keys.len() as u64,
            );
            return vec![None; keys.len()];
        }
        let mut lookup = Vec::with_capacity(keys.len() * 2);
        for pair in keys {
            lookup.push(LookupKey {
                digest: &pair.shared,
                kind: pair.kind,
                type_name: &pair.type_name,
                scoped: false,
            });
            if let Some(scoped) = &pair.scoped {
                lookup.push(LookupKey {
                    digest: scoped,
                    kind: pair.kind,
                    type_name: &pair.type_name,
                    scoped: true,
                });
            }
        }
        let Some(found) = self.get_many(subgraph_name, &lookup).await else {
            return vec![None; keys.len()];
        };
        // each pair's results in the order they count: scoped first. Nothing after an entry
        // counts
        let mut found = found.into_iter();
        let candidates: Vec<SmallVec<[(bool, Stored); 2]>> = keys
            .iter()
            .map(|pair| {
                let shared = found.next().flatten();
                let scoped = pair.scoped.and_then(|_| found.next().flatten());
                let mut candidates = SmallVec::new();
                for (is_scoped, stored) in [(true, scoped), (false, shared)] {
                    let Some(stored) = stored else { continue };
                    let entry = matches!(stored, Stored::Entry(_));
                    candidates.push((is_scoped, stored));
                    if entry {
                        break;
                    }
                }
                candidates
            })
            .collect();

        // the variants of every record, in one more round trip
        let mut variants: Vec<([u8; 32], &CacheKeyPair, bool)> = Vec::new();
        for (pair, candidates) in keys.iter().zip(&candidates) {
            for (scoped, stored) in candidates {
                let Stored::Record(record) = stored else {
                    continue;
                };
                let digest = if *scoped {
                    pair.scoped.expect("a scoped result has a scoped key")
                } else {
                    pair.shared
                };
                // kept for a write of this key, which merges the record's sets
                self.records
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(digest, Arc::clone(record));
                for set in &record.sets {
                    variants.push((variant_digest(&digest, set, headers), pair, *scoped));
                }
            }
        }
        let read = if variants.is_empty() {
            Vec::new()
        } else {
            let lookup: Vec<LookupKey> = variants
                .iter()
                .map(|(digest, pair, scoped)| LookupKey {
                    digest,
                    kind: pair.kind,
                    type_name: &pair.type_name,
                    scoped: *scoped,
                })
                .collect();
            // a failure leaves the records' keys missed, not the entries found
            self.get_many(subgraph_name, &lookup)
                .await
                .unwrap_or_else(|| vec![None; variants.len()])
        };

        // the first that holds a response: an entry, or a record's first set that hit
        let mut read = read.into_iter();
        candidates
            .into_iter()
            .map(|candidates| {
                let mut hit = None;
                for (_, stored) in candidates {
                    let found = match stored {
                        Stored::Entry(entry) => Some(entry),
                        Stored::Record(record) => {
                            // all of them, so the next record's come next
                            let variants: SmallVec<[_; 2]> =
                                read.by_ref().take(record.sets.len()).collect();
                            variants.into_iter().find_map(|variant| match variant {
                                Some(Stored::Entry(entry)) => Some(entry),
                                _ => None,
                            })
                        }
                    };
                    hit = hit.or(found);
                }
                hit
            })
            .collect()
    }

    /// Counts how a fetch's [`Self::lookup`] went, once the caller knows which entries it
    /// used: an entry it couldn't use, and sends to the subgraph after all, is a miss. Under
    /// the client's `no-cache` the lookup already counted its keys as a bypass.
    pub fn record_hits(&self, subgraph_name: &str, kind: FetchKind, lookups: usize, hits: usize) {
        if lookups == 0 {
            return;
        }
        let metrics = &self.cache.metrics;
        let fetch = ResponseCacheFetch::of(lookups, hits, self.directives.skip_read);
        metrics.record_fetch(self.supergraph, subgraph_name, kind, fetch);
        if self.directives.skip_read {
            return;
        }
        self.hits.fetch_add(hits as u64, Ordering::Relaxed);
        for (result, count) in [
            (ResponseCacheLookup::Hit, hits),
            (ResponseCacheLookup::Miss, lookups - hits),
        ] {
            metrics.record_lookups(self.supergraph, subgraph_name, kind, result, count as u64);
        }
    }

    /// Counts entries of a fetched response that aren't written, and why.
    pub fn record_not_stored(&self, subgraph_name: &str, reason: ResponseCacheWrite, count: u64) {
        self.cache
            .metrics
            .record_writes(self.supergraph, subgraph_name, reason, count);
    }

    /// The store decision for a miss. Made once, before the response headers reach the
    /// client header merge. `hints` are summed from [`Self::fetch_hints`].
    /// `entries` is how many entries the response would make, counted when none are written.
    /// `plugins_change_headers` when a plugin can change the request's headers after they're
    /// keyed.
    #[allow(clippy::too_many_arguments)]
    pub fn decide(
        &self,
        subgraph_name: &str,
        policy: &SubgraphPolicy,
        had_credentials: bool,
        response: &SubgraphResponse,
        hints: Option<HintSummary>,
        entries: usize,
        plugins_change_headers: bool,
    ) -> StoreDecision {
        let decision = decision::decide(&StoreInput {
            status: response.status,
            response_headers: response.headers.as_deref(),
            had_credentials,
            fallback_ttl: policy.fallback_ttl,
            key_headers: &policy.key_headers,
            hints,
            plugins_change_headers,
        });
        let mut varied = self.varied.lock().unwrap_or_else(PoisonError::into_inner);
        varied.add(&decision.vary);
        if decision.vary_any {
            varied.add_any();
        }
        drop(varied);
        let not_stored = match decision.refused {
            _ if !self.writes() => Some(ResponseCacheWrite::Bypass),
            refused => refused,
        };
        if let Some(reason) = not_stored {
            self.record_not_stored(subgraph_name, reason, entries as u64);
        }
        decision
    }

    /// Explains the entries of a response, when the client asked. `keys` are the entries it makes,
    /// each with the `_entities` field it's in.
    pub fn explain_response<'k>(
        &self,
        keys: impl Iterator<Item = (&'k str, &'k CacheKeyPair)>,
        decision: &StoreDecision,
        fetch: Option<&FetchHints>,
    ) {
        if let Some(explanation) = &self.explanation {
            explanation.responded(keys, decision, fetch, self.writes());
        }
    }

    fn explain_write(&self, digest: &[u8; 32], result: Result<(), ResponseCacheWrite>) {
        if let Some(explanation) = &self.explanation {
            explanation.written(digest, result);
        }
    }

    /// The request's explanation, when the client asked for one.
    pub fn explanation(&self) -> Option<&explain::Explanation> {
        self.explanation.as_ref()
    }

    /// Whether the client's `no-cache` skips the cache.
    pub fn skips_read(&self) -> bool {
        self.directives.skip_read
    }

    /// Adds `extensions.responseCache`, when the client asked. `headers` are the client's, after
    /// the `Cache-Control` merge.
    pub fn add_explanation(
        &self,
        headers: &crate::executor::headers::response::ResponseHeaderAggregator,
        extensions: &mut std::collections::HashMap<String, sonic_rs::Value>,
    ) {
        let Some(explanation) = &self.explanation else {
            return;
        };
        let cache_control = headers
            .entries
            .get(&http::header::CACHE_CONTROL)
            .and_then(|(_, values)| values.last())
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        if let Some(report) = explanation.report(cache_control) {
            extensions.insert(explain::EXTENSION.to_string(), report);
        }
    }

    /// The fetch's `@cacheControl` hints, compiled once per plan. `None` when the supergraph
    /// doesn't link the spec or the subgraph doesn't use it.
    pub fn fetch_hints<'o>(
        &self,
        plans: &'o FetchCachePlans,
        subgraph_name: &str,
        policy: &SubgraphPolicy,
        operation: &SubgraphFetchOperation,
        metadata: &SchemaMetadata,
    ) -> Option<&'o FetchHints> {
        let hints = self.hints?.subgraph(subgraph_name)?;
        let fetch = plans.hints.get_or_init(|| {
            FetchHints::compile(
                &operation.document_str,
                metadata,
                hints,
                policy.missing_max_age,
                policy.missing_scope,
            )
        });
        Some(fetch)
    }

    /// Whether anything of this request is stored. False under the client's `no-store`.
    pub fn writes(&self) -> bool {
        !self.directives.skip_write
    }

    /// Whether a response with this decision gets stored, so tags are only built for those.
    pub fn will_store(&self, decision: &StoreDecision) -> bool {
        self.writes() && decision.store.is_some()
    }

    /// Stores a root fetch's data. Called before output rewrites change it. `tags` are the
    /// entities and cache tags in its data, `fetch` comes from [`Self::fetch_hints`].
    #[allow(clippy::too_many_arguments)]
    pub fn store_root(
        &self,
        subgraph_name: &str,
        policy: &SubgraphPolicy,
        miss: &RootMiss,
        decision: &StoreDecision,
        fetch: Option<&FetchHints>,
        response: &SubgraphResponse,
        tags: Result<Vec<Tag>, UnmatchedTags>,
    ) {
        let Some(store) = decision.store.as_ref().filter(|_| self.writes()) else {
            return;
        };
        let not_stored = |reason| {
            self.record_not_stored(subgraph_name, reason, 1);
            self.explain_write(&miss.key.shared, Err(reason));
        };
        let max_age = fetch.and_then(|fetch| fetch.root().max_age);
        let Some(lifetime) = store.lifetime(max_age) else {
            return not_stored(no_lifetime(store, max_age));
        };
        let Ok(tags) = tags else {
            self.log_unmatched_tags(subgraph_name, 1);
            return not_stored(ResponseCacheWrite::UnmatchedTags);
        };
        if response
            .errors
            .as_ref()
            .is_some_and(|errors| !errors.is_empty())
        {
            return not_stored(ResponseCacheWrite::Errors);
        }
        let mut body = BytesMut::from(&b"{\"data\":"[..]);
        let mut writer = (&mut body).writer();
        if sonic_rs::to_writer(&mut writer, &response.data).is_err() {
            return not_stored(ResponseCacheWrite::Failed);
        }
        body.put_u8(b'}');
        let Some(entry) = new_entry(
            &miss.key,
            lifetime,
            decision.private,
            body.freeze(),
            tags,
            &decision.vary,
        ) else {
            return not_stored(ResponseCacheWrite::PrivateWithoutScope);
        };
        let entry = self.with_variant(entry, decision, &miss.headers);
        self.spawn_write(subgraph_name, policy.indexes, vec![entry]);
    }

    /// An entry of a response that varies on headers outside its key goes under its variant
    /// for `headers`, with a record of the names under its own digest. The record keeps the
    /// sets of the one the lookup found.
    fn with_variant(
        &self,
        mut new: NewEntry,
        decision: &StoreDecision,
        headers: &HeaderMap,
    ) -> NewEntry {
        if decision.variant.is_empty() {
            return new;
        }
        let digest = new.digest;
        let found = self
            .records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&digest)
            .cloned();
        let record = VaryRecord::merged(
            decision.variant.clone(),
            new.entry.meta.expires_at,
            found.as_deref(),
        );
        new.digest = variant_digest(&digest, &decision.variant, headers);
        new.record = Some((digest, record));
        new
    }

    /// Stores the entities of an `_entities` response. Called right after the entities are
    /// taken out of the response, before output rewrites and the merge move them. `fetch`
    /// comes from [`Self::fetch_hints`]. Each entity gets its own lifetime from its type's
    /// hints.
    pub fn store_entities(
        &self,
        subgraph_name: &str,
        policy: &SubgraphPolicy,
        decision: &StoreDecision,
        fetch: Option<&FetchHints>,
        response: EntitiesResponse<'_>,
    ) {
        let EntitiesResponse {
            alias,
            keys,
            errors,
            entities,
            tags,
            headers,
        } = response;
        let Some(store) = decision.store.as_ref().filter(|_| self.writes()) else {
            return;
        };
        let Some(storable) = errors::storable_entities(errors, entities, keys.len()) else {
            debug!(
                target: targets::CORE,
                subgraph = subgraph_name,
                "entities not cached: errors that point to no entity, or a length mismatch"
            );
            let keyed = keys.iter().flatten();
            for pair in keyed.clone() {
                self.explain_write(&pair.shared, Err(ResponseCacheWrite::Errors));
            }
            let count = keyed.count() as u64;
            self.record_not_stored(subgraph_name, ResponseCacheWrite::Errors, count);
            return;
        };
        let mut entries = Vec::new();
        // entries not written, by reason, counted once at the end
        let mut skipped: SmallVec<[(ResponseCacheWrite, u64); 4]> = SmallVec::new();
        let mut skip = |pair: &CacheKeyPair, reason| {
            self.explain_write(&pair.shared, Err(reason));
            match skipped.iter_mut().find(|(known, _)| *known == reason) {
                Some((_, count)) => *count += 1,
                None => skipped.push((reason, 1)),
            }
        };
        for (((entity, key), storable), tags) in entities.iter().zip(keys).zip(storable).zip(tags) {
            let Some(pair) = key.as_ref() else {
                continue;
            };
            if !storable {
                skip(pair, ResponseCacheWrite::Errors);
                continue;
            }
            let hint = fetch.map_or(Hint::default(), |fetch| {
                fetch.entity(alias, &pair.type_name)
            });
            let Some(lifetime) = store.lifetime(hint.max_age) else {
                skip(pair, no_lifetime(store, hint.max_age));
                continue;
            };
            let Ok(tags) = tags else {
                skip(pair, ResponseCacheWrite::UnmatchedTags);
                continue;
            };
            let Ok(body) = sonic_rs::to_vec(entity) else {
                skip(pair, ResponseCacheWrite::Failed);
                continue;
            };
            match new_entry(
                pair,
                lifetime,
                decision.private_with(hint.scope),
                Bytes::from(body),
                tags,
                &decision.vary,
            ) {
                Some(entry) => entries.push(self.with_variant(entry, decision, headers)),
                None => skip(pair, ResponseCacheWrite::PrivateWithoutScope),
            }
        }
        for (reason, count) in skipped {
            if reason == ResponseCacheWrite::UnmatchedTags {
                self.log_unmatched_tags(subgraph_name, count);
            }
            self.record_not_stored(subgraph_name, reason, count);
        }
        self.spawn_write(subgraph_name, policy.indexes, entries);
    }

    fn log_unmatched_tags(&self, subgraph_name: &str, count: u64) {
        debug!(
            target: targets::CORE,
            subgraph = subgraph_name,
            count,
            "entries not cached: their cache tags couldn't be matched or built"
        );
    }

    /// Drops entries over `max_entry_size`, and all of them when the request is older than
    /// [`MAX_WRITE_AGE_MS`], then writes the rest on a spawned task, with the tags `indexes`
    /// take. The client response never waits for it.
    fn spawn_write(&self, subgraph_name: &str, indexes: IndexSet, mut entries: Vec<NewEntry>) {
        let max = self.cache.max_entry_size;
        let before = entries.len();
        entries.retain(|entry| {
            let fits = entry.entry.body.len() <= max;
            if !fits {
                self.explain_write(entry.key_digest(), Err(ResponseCacheWrite::TooLarge));
            }
            fits
        });
        let subgraph: Arc<str> = subgraph_name.into();
        for entry in &mut entries {
            entry.tags.retain(|tag| indexes.covers(tag));
            if indexes.type_ {
                entry.tags.push(Tag::Type {
                    subgraph: Arc::clone(&subgraph),
                    type_name: Arc::clone(&entry.type_name),
                });
            }
            if indexes.subgraph {
                entry.tags.push(Tag::Subgraph(Arc::clone(&subgraph)));
            }
        }
        let lookup_started = self.lookup_started;
        self.record_not_stored(
            subgraph_name,
            ResponseCacheWrite::TooLarge,
            (before - entries.len()) as u64,
        );
        if entries.is_empty() {
            return;
        }
        if now_millis().saturating_sub(lookup_started) > MAX_WRITE_AGE_MS {
            self.record_not_stored(
                subgraph_name,
                ResponseCacheWrite::TooOld,
                entries.len() as u64,
            );
            for entry in &entries {
                self.explain_write(entry.key_digest(), Err(ResponseCacheWrite::TooOld));
            }
            return;
        }
        for entry in &entries {
            self.explain_write(entry.key_digest(), Ok(()));
        }
        let cache = Arc::clone(self.cache);
        let supergraph = Arc::clone(self.supergraph);
        #[cfg(feature = "testing")]
        let pending = PendingWrite::start(&self.cache.pending_writes);
        tokio::spawn(async move {
            #[cfg(feature = "testing")]
            let _pending = pending;
            let count = entries.len() as u64;
            let started = Instant::now();
            let written = cache.store.write(&subgraph, entries, lookup_started).await;
            cache.metrics.record_store_duration(
                ResponseCacheOperation::Write,
                written.is_ok(),
                started.elapsed().as_secs_f64(),
            );
            let result = match written {
                Ok(()) => ResponseCacheWrite::Stored,
                Err(error) => {
                    store_failure(
                        &cache.last_warning,
                        cache.store.backend(),
                        ResponseCacheOperation::Write,
                        &subgraph,
                        &error,
                    );
                    ResponseCacheWrite::Failed
                }
            };
            cache
                .metrics
                .record_writes(&supergraph, &subgraph, result, count);
        });
    }
}

/// Why a storable response gave an entry no lifetime: none to give (a `maxAge` of 0
/// included), or its `Age` used it up.
fn no_lifetime(store: &decision::Storable, max_age: Option<u32>) -> ResponseCacheWrite {
    if max_age == Some(0) || (store.header_ttl.is_none() && max_age.is_none()) {
        ResponseCacheWrite::NoLifetime
    } else {
        ResponseCacheWrite::Expired
    }
}

/// The entry for a response, under the shared key, or the scoped one when it's private.
/// `None` for a private response without a scope id. It keeps its cache tags with the CDN
/// header off too, so entries stored before it was on still list them. `vary` are the
/// request headers the response varied on.
fn new_entry(
    pair: &CacheKeyPair,
    lifetime: Lifetime,
    private: bool,
    body: Bytes,
    mut tags: Vec<Tag>,
    vary: &VaryNames,
) -> Option<NewEntry> {
    let cache_tags = CacheTags::new(tags.iter().filter_map(|tag| match tag {
        Tag::CacheTag { tag, .. } => Some(&**tag),
        _ => None,
    }));
    let (digest, scoped) = if private {
        tags.push(Tag::Scope(pair.scope?.0));
        (pair.scoped?, true)
    } else {
        (pair.shared, false)
    };
    let stored_at = now_millis();
    Some(NewEntry {
        digest,
        kind: pair.kind,
        type_name: Arc::clone(&pair.type_name),
        scoped,
        tags,
        entry: CachedEntry {
            meta: EntryMeta {
                stored_at,
                expires_at: stored_at + lifetime.ttl.as_millis() as u64,
                age: lifetime.age,
                cache_control: lifetime.cache_control,
                from_fallback: lifetime.from_fallback,
                private,
                cache_tags,
                vary: vary.clone(),
            },
            body,
        },
        record: None,
    })
}

/// What a job carries for the response cache. `M` is [`RootMiss`] or [`EntityMiss`].
pub enum JobCache<M> {
    /// A miss: what's needed to store the response.
    Miss(M),
    /// A hit: only what the CDN cache tag header needs.
    Hit(HitCdnTags),
}

pub struct HitCdnTags {
    pub type_names: Vec<Arc<str>>,
    /// The cache tags each hit entry was stored with, sharing its bytes.
    pub cache_tags: Vec<CacheTags>,
}

impl HitCdnTags {
    pub fn new<'a>(
        keys: impl IntoIterator<Item = &'a CacheKeyPair>,
        entries: impl IntoIterator<Item = &'a CachedEntry>,
    ) -> Self {
        // a batch's entities are mostly one type in a row, so repeats of the last one are
        // skipped before the sort
        let mut type_names: Vec<Arc<str>> = Vec::new();
        for key in keys {
            if type_names.last().is_none_or(|last| *last != key.type_name) {
                type_names.push(Arc::clone(&key.type_name));
            }
        }
        type_names.sort_unstable();
        type_names.dedup();
        let cache_tags = entries
            .into_iter()
            .map(|entry| entry.meta.cache_tags.clone())
            .filter(|tags| !tags.as_bytes().is_empty())
            .collect();
        Self {
            type_names,
            cache_tags,
        }
    }
}

fn hit_headers(cache_control: HeaderValue) -> Arc<HeaderMap> {
    let mut headers = HeaderMap::with_capacity(1);
    headers.insert(http::header::CACHE_CONTROL, cache_control);
    Arc::new(headers)
}

/// A root hit as a subgraph response, with the aged `Cache-Control`. `None` when the body
/// doesn't parse, which counts as a miss.
pub fn root_hit_response(
    entry: &CachedEntry,
    custom_scalar_paths: Option<&CustomScalarPaths>,
) -> Option<SubgraphResponse<'static>> {
    let mut response =
        SubgraphResponse::deserialize_from_bytes(entry.body.clone(), custom_scalar_paths).ok()?;
    response.headers = Some(hit_headers(entry.client_cache_control(now_millis())));
    response.status = Some(StatusCode::OK);
    Some(response)
}

/// Cached entities as one `{"data":{"_entities":[…]}}` response, in the given order, or one
/// list per alias for a `BatchFetch`. Its `Cache-Control` merges every entity's, so one private
/// entity makes it private and the shortest lifetime wins.
pub fn entity_hits_response(
    lists: &[(&str, &[&CachedEntry])],
    custom_scalar_paths: Option<&CustomScalarPaths>,
) -> Option<SubgraphResponse<'static>> {
    entity_hits_response_at(lists, custom_scalar_paths, now_millis())
}

/// [`entity_hits_response`] at `now` (milliseconds since the epoch), so tests control the clock.
fn entity_hits_response_at(
    lists: &[(&str, &[&CachedEntry])],
    custom_scalar_paths: Option<&CustomScalarPaths>,
    now: u64,
) -> Option<SubgraphResponse<'static>> {
    let entries = || lists.iter().flat_map(|(_, entries)| entries.iter());
    let cache_control =
        decision::merged_header(entries().map(|entry| entry.aged_cache_control(now)))?;
    let size: usize = lists
        .iter()
        .map(|(name, _)| name.len() + 4)
        .chain(entries().map(|entry| entry.body.len() + 1))
        .sum();
    let mut body = BytesMut::with_capacity(size + 16);
    body.put_slice(b"{\"data\":{");
    for (list, (name, entries)) in lists.iter().enumerate() {
        if list > 0 {
            body.put_u8(b',');
        }
        // aliases and `_entities` are GraphQL names, nothing to escape
        body.put_u8(b'"');
        body.put_slice(name.as_bytes());
        body.put_slice(b"\":[");
        for (index, entry) in entries.iter().enumerate() {
            if index > 0 {
                body.put_u8(b',');
            }
            body.put_slice(&entry.body);
        }
        body.put_u8(b']');
    }
    body.put_slice(b"}}");
    let mut response =
        SubgraphResponse::deserialize_from_bytes(body.freeze(), custom_scalar_paths).ok()?;
    response.headers = Some(hit_headers(cache_control));
    response.status = Some(StatusCode::OK);
    Some(response)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::executor::headers::cache_control::CacheControl;
    use ntex::http::header::{HeaderName, HeaderValue as NtexHeaderValue};

    const TEST_TTL: Duration = Duration::from_secs(60);

    #[test]
    fn a_zero_max_age_is_no_lifetime_not_expired() {
        let store = |header_ttl, age| decision::Storable {
            header_ttl,
            from_fallback: false,
            cache_control: CacheControl::default(),
            age,
        };
        let no_lifetime = ResponseCacheWrite::NoLifetime;
        // nothing gave a lifetime
        assert_eq!(super::no_lifetime(&store(None, 0), None), no_lifetime);
        // @cacheControl said 0, or a field without maxAge counted as 0
        assert_eq!(
            super::no_lifetime(&store(Some(TEST_TTL), 0), Some(0)),
            no_lifetime
        );
        // a maxAge of 5 that an Age of 10 used up
        assert_eq!(
            super::no_lifetime(&store(None, 10), Some(5)),
            ResponseCacheWrite::Expired
        );
    }

    fn headers(values: &[&'static str]) -> NtexHeaderMap {
        let mut map = NtexHeaderMap::new();
        for value in values {
            map.append(
                HeaderName::from_static("cache-control"),
                NtexHeaderValue::from_static(value),
            );
        }
        map
    }

    #[test]
    fn client_directives_are_found_by_token() {
        let both = ClientDirectives::from_client_headers(
            &headers(&["max-stale, No-Cache", "no-store"]),
            true,
        );
        assert!(both.skip_read && both.skip_write);
        let none = ClientDirectives::from_client_headers(&headers(&["max-age=0, max-stale"]), true);
        assert_eq!(none, ClientDirectives::default());
        let only = ClientDirectives::from_client_headers(&headers(&["Only-If-Cached"]), true);
        assert!(only.only_if_cached && !only.skip_read && !only.skip_write);
        let off = ClientDirectives::from_client_headers(&headers(&["no-cache"]), false);
        assert_eq!(off, ClientDirectives::default());
    }

    #[test]
    fn private_without_scope_isnt_stored() {
        let pair = CacheKeyPair {
            kind: key::FetchKind::Root,
            type_name: "Query".into(),
            shared: [1; 32],
            scoped: None,
            scope: None,
        };
        let lifetime = || Lifetime {
            ttl: TEST_TTL,
            from_fallback: false,
            cache_control: Default::default(),
            age: 0,
        };
        assert!(new_entry(
            &pair,
            lifetime(),
            true,
            Bytes::new(),
            vec![],
            &VaryNames::default()
        )
        .is_none());
        let scoped = CacheKeyPair {
            scoped: Some([2; 32]),
            scope: key::ScopeId::new("user-1"),
            ..pair
        };
        let entry = new_entry(
            &scoped,
            lifetime(),
            true,
            Bytes::new(),
            vec![],
            &VaryNames::default(),
        )
        .unwrap();
        assert_eq!(entry.digest, [2; 32]);
        assert!(entry.scoped);
        // a private entry is indexed by its scope, so `kind: scope` finds it
        assert_eq!(
            entry.tags,
            vec![Tag::Scope(key::ScopeId::new("user-1").unwrap().0)]
        );
    }

    /// A cache with the memory store, and a client request to run through it.
    async fn cache_and_client() -> (SupergraphCache, ClientRequestDetails<'static>) {
        use crate::executor::execution::client_request_details::{
            JwtRequestDetails, OperationDetails,
        };
        let config = ResponseCacheConfig {
            enabled: true,
            ..Default::default()
        };
        let cache = ResponseCache::from_config(&config, Default::default())
            .await
            .unwrap()
            .unwrap();
        let client = ClientRequestDetails {
            method: &http::Method::POST,
            url: Box::leak(Box::new("http://example.com".parse().unwrap())),
            headers: NtexHeaderMap::new().into(),
            operation: OperationDetails {
                name: None,
                query: "{ __typename }",
                kind: "query",
            },
            jwt: JwtRequestDetails::Unauthenticated.into(),
            path_params: Default::default(),
        };
        let cache = SupergraphCache {
            cache,
            hints: None,
            supergraph_name: "default".into(),
        };
        (cache, client)
    }

    #[tokio::test]
    async fn entries_the_caller_cant_use_count_as_misses() {
        use crate::query_planner::state::supergraph_state::OperationKind;
        let (cache, client) = cache_and_client().await;
        let request = cache.for_request(&client, &OperationKind::Query).unwrap();
        let pair = CacheKeyPair {
            kind: key::FetchKind::Root,
            type_name: "Query".into(),
            shared: [1; 32],
            scoped: None,
            scope: None,
        };
        let lifetime = Lifetime {
            ttl: TEST_TTL,
            from_fallback: false,
            cache_control: Default::default(),
            age: 0,
        };
        let entry = new_entry(
            &pair,
            lifetime,
            false,
            Bytes::new(),
            vec![],
            &VaryNames::default(),
        );
        cache
            .cache
            .store()
            .write("products", entry.into_iter().collect(), now_millis())
            .await
            .unwrap();

        // found, but the caller couldn't build a response from it and asked the subgraph
        assert!(request
            .lookup("products", &[&pair], &HeaderMap::new())
            .await[0]
            .is_some());
        request.record_hits("products", FetchKind::Root, 1, 0);
        assert_eq!(request.debug_status(), Some("hive-router; fwd=uri-miss"));
        request
            .lookup("products", &[&pair], &HeaderMap::new())
            .await;
        request.record_hits("products", FetchKind::Root, 1, 1);
        assert_eq!(
            request.debug_status(),
            Some("hive-router; fwd=uri-miss; detail=partial")
        );
    }

    /// A record's variants are read in a second round trip, for every key at once. The first
    /// set that hits counts, and scoped beats shared, an entry or a record's variant alike.
    #[tokio::test]
    async fn records_resolve_to_their_variants() {
        use crate::query_planner::state::supergraph_state::OperationKind;
        let (cache, client) = cache_and_client().await;
        let request = cache.for_request(&client, &OperationKind::Query).unwrap();
        let headers = |pairs: &[(&'static str, &'static str)]| {
            let mut map = HeaderMap::new();
            for (name, value) in pairs {
                map.insert(*name, HeaderValue::from_static(value));
            }
            map
        };
        let names = |names: &[&'static str]| {
            VaryNames::new(names.iter().map(|name| http::HeaderName::from_static(name)))
        };
        let (tenant, region) = (names(&["x-tenant"]), names(&["x-region"]));
        let now = now_millis();
        let entry = |digest: [u8; 32], scoped: bool, body: &'static str| NewEntry {
            digest,
            kind: FetchKind::Root,
            type_name: "Query".into(),
            scoped,
            tags: vec![],
            entry: CachedEntry {
                meta: EntryMeta {
                    stored_at: now,
                    expires_at: now + 60_000,
                    age: 0,
                    cache_control: CacheControl::default(),
                    from_fallback: false,
                    private: false,
                    cache_tags: CacheTags::default(),
                    vary: VaryNames::default(),
                },
                body: Bytes::from_static(body.as_bytes()),
            },
            record: None,
        };
        // a variant of `digest` for `set` and `values`, and the record of `sets`
        let variant = |digest: [u8; 32],
                       scoped: bool,
                       sets: &[&VaryNames],
                       set: &VaryNames,
                       values: &HeaderMap,
                       body: &'static str| {
            let mut new = entry(variant_digest(&digest, set, values), scoped, body);
            new.entry.meta.vary = set.clone();
            new.record = Some((
                digest,
                VaryRecord {
                    expires_at: now + 60_000,
                    sets: sets.iter().map(|set| (*set).clone()).collect(),
                },
            ));
            new
        };
        let a = headers(&[("x-tenant", "a"), ("x-region", "eu")]);
        let b = headers(&[("x-tenant", "b")]);
        let pair = |i: u8| CacheKeyPair {
            kind: FetchKind::Root,
            type_name: "Query".into(),
            shared: [10 + i; 32],
            scoped: Some([20 + i; 32]),
            scope: key::ScopeId::new("user"),
        };
        let shared = |i: u8| [10 + i; 32];
        let scoped = |i: u8| [20 + i; 32];
        cache
            .cache
            .store()
            .write(
                "products",
                vec![
                    // 0: a shared variant for this tenant
                    variant(shared(0), false, &[&tenant], &tenant, &a, "a"),
                    // 1: only another tenant's
                    variant(shared(1), false, &[&tenant], &tenant, &b, "b"),
                    // 2: a scoped variant beats a shared entry
                    variant(scoped(2), true, &[&tenant], &tenant, &a, "scoped a"),
                    entry(shared(2), false, "shared"),
                    // 3: a shared entry, when the scoped variants miss
                    variant(scoped(3), true, &[&tenant], &tenant, &b, "scoped b"),
                    entry(shared(3), false, "shared"),
                    // 4: a scoped entry, whatever the shared record has
                    entry(scoped(4), true, "scoped"),
                    variant(shared(4), false, &[&tenant], &tenant, &a, "a"),
                    // 5: the first set that hits
                    variant(shared(5), false, &[&region, &tenant], &tenant, &a, "tenant"),
                ],
                now,
            )
            .await
            .unwrap();
        let pairs: Vec<CacheKeyPair> = (0..6).map(pair).collect();
        let found = request
            .lookup("products", &pairs.iter().collect::<Vec<_>>(), &a)
            .await;
        let bodies: Vec<Option<&[u8]>> = found
            .iter()
            .map(|entry| entry.as_ref().map(|entry| &entry.body[..]))
            .collect();
        assert_eq!(
            bodies,
            [
                Some(&b"a"[..]),
                None,
                Some(b"scoped a"),
                Some(b"shared"),
                Some(b"scoped"),
                Some(b"tenant"),
            ]
        );
        // a hit's names are what the response varied on
        assert_eq!(found[0].as_ref().unwrap().meta.vary, tenant);
        // the records are kept for writes, by the digest they're under
        let records = request.records.lock().unwrap();
        assert_eq!(records[&shared(1)].sets, vec![tenant.clone()]);
        assert_eq!(records[&scoped(3)].sets, vec![tenant.clone()]);
        assert!(
            !records.contains_key(&shared(4)),
            "after an entry, nothing counts"
        );
        drop(records);

        // a write merges the found record's sets, the new one first
        let decision = StoreDecision {
            variant: region.clone(),
            ..Default::default()
        };
        let written = request.with_variant(entry(shared(5), false, "x"), &decision, &a);
        let (digest, record) = written.record.unwrap();
        assert_eq!(digest, shared(5));
        assert_eq!(record.sets, vec![region.clone(), tenant.clone()]);
        assert_eq!(written.digest, variant_digest(&shared(5), &region, &a));
    }

    /// When the test entries are stored and read, so no time passes between the two.
    const NOW: u64 = 1_700_000_000_000;

    fn hit(cache_control: CacheControl, ttl_secs: u64, private: bool) -> CachedEntry {
        let now = NOW;
        CachedEntry {
            meta: EntryMeta {
                stored_at: now,
                expires_at: now + ttl_secs * 1000,
                age: 0,
                cache_control,
                from_fallback: false,
                private,
                cache_tags: CacheTags::default(),
                vary: VaryNames::default(),
            },
            body: Bytes::from_static(br#"{"upc":"1"}"#),
        }
    }

    #[test]
    fn entity_hits_merge_every_entrys_header() {
        let header = |entries: &[&CachedEntry]| {
            let response = entity_hits_response_at(&[("_entities", entries)], None, NOW).unwrap();
            response.headers.unwrap()[http::header::CACHE_CONTROL]
                .to_str()
                .unwrap()
                .to_string()
        };
        // a shared entry closer to expiring doesn't hide the private one
        let shared = hit(
            CacheControl {
                is_public: true,
                max_age: Some(10),
                ..Default::default()
            },
            10,
            false,
        );
        let private = hit(
            CacheControl {
                is_private: true,
                max_age: Some(60),
                ..Default::default()
            },
            60,
            true,
        );
        assert_eq!(header(&[&shared, &private]), "private, max-age=10");
        // browsers get the shortest max-age, CDNs the shortest of each entry's s-maxage,
        // else max-age
        let short_shared = hit(
            CacheControl {
                max_age: Some(100),
                s_maxage: Some(10),
                ..Default::default()
            },
            10,
            false,
        );
        let short_max_age = hit(
            CacheControl {
                max_age: Some(20),
                ..Default::default()
            },
            20,
            false,
        );
        assert_eq!(
            header(&[&short_shared, &short_max_age]),
            "max-age=20, s-maxage=10"
        );
    }
}
