//! Caches subgraph responses: root fetches as a whole, entity fetches per entity.

pub mod cdn;
pub mod errors;
pub mod invalidation;
pub mod key;
pub mod lifetimes;
pub mod policy;
pub mod schema_hash;
pub mod store;
pub mod tags;

use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock, PoisonError,
    },
    time::Instant,
};

#[cfg(test)]
use std::time::Duration;

use ahash::HashSet as AHashSet;
use bytes::{BufMut, Bytes, BytesMut};
use http::{HeaderMap, HeaderValue, StatusCode};
use ntex::http::HeaderMap as NtexHeaderMap;
use smallvec::SmallVec;
use tracing::{debug, warn, Instrument};

use crate::{
    config::response_cache::{ResponseCacheConfig, StorageKind},
    executor::{
        execution::client_request_details::ClientRequestDetails,
        headers::{
            cache_control::{self, Lifetime, StoreDecision, StoreInput},
            plan::HeaderAggregationStrategy,
        },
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
                ResponseCacheFetch, ResponseCacheLookup, ResponseCacheOperation,
                ResponseCacheStoreResult, ResponseCacheWrite,
            },
            response_cache_metrics::ResponseCacheMetrics,
        },
        traces::spans::response_cache::ResponseCacheLookupSpan,
    },
    vrl::expressions::{ExecutableProgram, ExpressionCompileError, VrlProgram, VrlValue},
};

use self::{
    key::{CacheKeyPair, FetchKind, ScopeId},
    lifetimes::{CacheControlHints, FetchHints, Hint, HintSummary},
    policy::{IndexSet, PolicyScope, SubgraphPolicies, SubgraphPolicy},
    store::{
        now_millis, CacheStore, CacheTags, CachedEntry, EntryMeta, LookupKey, MemoryStore,
        NewEntry, RedisStore, MAX_WRITE_AGE_MS,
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
    tag_plan: OnceLock<Option<RootTagPlan>>,
    hints: OnceLock<Option<FetchHints>>,
}

impl FetchCachePlans {
    /// The root tag plan, compiled with `compile` the first time it's asked for. `None` when
    /// the operation doesn't parse.
    pub fn root_tag_plan(
        &self,
        compile: impl FnOnce() -> Option<RootTagPlan>,
    ) -> Option<&RootTagPlan> {
        self.tag_plan.get_or_init(compile).as_ref()
    }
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
    client_cache_control: bool,
    max_entry_size: usize,
    /// Unix seconds of the last store failure warning, so they're logged at most once a second.
    last_warning: Arc<AtomicU64>,
    metrics: ResponseCacheMetrics,
    /// Writes update the tag indexes only when the invalidation endpoint is on.
    invalidation: bool,
    cdn: cdn::CdnHeaders,
    debug_header: bool,
}

/// Says how the request's cache lookups went, when `debug_header` is on. The standard
/// `Cache-Status` (RFC 9211), so a CDN in front adds its own entry after ours.
static DEBUG_HEADER: http::HeaderName = http::HeaderName::from_static("cache-status");

impl ResponseCache {
    /// `None` when `enabled: false`. Compiles every scope expression and connects the store.
    pub async fn from_config(
        config: &ResponseCacheConfig,
        metrics: ResponseCacheMetrics,
    ) -> Result<Option<Arc<Self>>, ResponseCacheError> {
        if !config.enabled {
            return Ok(None);
        }
        let (policies, all_scope) = SubgraphPolicies::from_config(&config.subgraphs)?;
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
            client_cache_control: config.client_cache_control,
            max_entry_size: config.storage.max_entry_size.to_bytes() as usize,
            last_warning: Arc::new(AtomicU64::new(0)),
            metrics,
            invalidation: config.invalidation.enabled,
            cdn,
            debug_header: config.debug_header,
        })))
    }

    pub fn store(&self) -> &CacheStore {
        &self.store
    }

    /// The indexes a subgraph's writes update. None when invalidation is off.
    pub fn indexes(&self, subgraph_name: &str) -> IndexSet {
        if self.invalidation {
            self.policies.get(subgraph_name).indexes
        } else {
            IndexSet::NONE
        }
    }

    /// Whether the subgraph's private entries go into the scope index: it has a scope and
    /// the index is on.
    pub fn indexes_scopes(&self, subgraph_name: &str) -> bool {
        self.indexes(subgraph_name).scope
            && !matches!(self.policies.get(subgraph_name).scope, PolicyScope::None)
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
        let cache = &*self.cache;
        Some(RequestCache {
            cache,
            supergraph: &self.supergraph_name,
            client_request,
            hints: self.hints.as_deref(),
            directives: ClientDirectives::from_client_headers(
                &client_request.headers,
                cache.client_cache_control,
            ),
            all_scope: OnceLock::new(),
            own_scopes: Mutex::new(Vec::new()),
            lookup_started: now_millis(),
            lookups: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            unsatisfied: AtomicBool::new(false),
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
}

/// The cache, for one request.
pub struct RequestCache<'r> {
    cache: &'r ResponseCache,
    /// The supergraph's name, for the metrics.
    supergraph: &'r str,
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
    /// Keys looked up and found, for the debug header.
    lookups: AtomicU64,
    hits: AtomicU64,
    /// An `only-if-cached` request had a fetch the cache couldn't answer.
    unsatisfied: AtomicBool,
}

impl<'r> RequestCache<'r> {
    /// The tags worth building for a subgraph's entries: the ones its indexes take, and
    /// always its cache tags. Entries keep those for the CDN header, so turning the header on
    /// later finds them on entries already stored.
    pub fn indexes(&self, subgraph_name: &str) -> IndexSet {
        let mut indexes = self.cache.indexes(subgraph_name);
        indexes.cache_tag = true;
        indexes
    }

    pub fn collects_cdn_labels(&self) -> bool {
        self.cache.cdn.collects_labels()
    }

    /// Adds `Vary`, the CDN cache tag header and the debug header. Runs after the
    /// `Cache-Control` merge.
    pub fn apply_headers(
        &self,
        aggregator: &mut crate::executor::headers::response::ResponseHeaderAggregator,
        labels: Option<&cdn::CdnLabels<'_>>,
    ) {
        self.cache
            .cdn
            .apply(aggregator, labels, &self.cache.metrics, self.supergraph);
        if self.cache.debug_header {
            if let Some(status) = self.debug_status() {
                aggregator.entries.insert(
                    DEBUG_HEADER.clone(),
                    (
                        HeaderAggregationStrategy::Last,
                        vec![HeaderValue::from_static(status)],
                    ),
                );
            }
        }
    }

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

    /// Labels for the CDN cache tag header, when it's on.
    pub fn cdn_labels<'exec>(&self) -> Option<cdn::CdnLabels<'exec>> {
        self.cache.cdn.collects_labels().then(Default::default)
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
    /// scoped one when both exist. Everything is a miss on a store failure, or when the
    /// client sent `no-cache`. The caller counts hits with [`Self::record_hits`] once it knows
    /// which entries it used.
    pub async fn lookup(
        &self,
        subgraph_name: &str,
        keys: &[&CacheKeyPair],
    ) -> Vec<Option<Arc<CachedEntry>>> {
        if keys.is_empty() {
            return Vec::new();
        }
        let kind = keys[0].kind.as_str();
        let span = ResponseCacheLookupSpan::new(subgraph_name, kind, keys.len());
        let entries = self
            .lookup_inner(subgraph_name, kind, keys)
            .instrument(span.span.clone())
            .await;
        let hits = entries.iter().filter(|entry| entry.is_some()).count();
        span.record_result(keys.len(), hits, self.directives.skip_read);
        entries
    }

    async fn lookup_inner(
        &self,
        subgraph_name: &str,
        kind: &'static str,
        keys: &[&CacheKeyPair],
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
        let started = Instant::now();
        let found = self.cache.store.get_many(subgraph_name, &lookup).await;
        self.cache.metrics.record_store_duration(
            ResponseCacheOperation::Read,
            if found.is_ok() {
                ResponseCacheStoreResult::Ok
            } else {
                ResponseCacheStoreResult::Error
            },
            started.elapsed().as_secs_f64(),
        );
        let found = match found {
            Ok(found) => found,
            Err(error) => {
                store_failure(
                    &self.cache.last_warning,
                    self.cache.store.backend(),
                    ResponseCacheOperation::Read,
                    subgraph_name,
                    &error,
                );
                return vec![None; keys.len()];
            }
        };
        let mut found = found.into_iter();
        keys.iter()
            .map(|pair| {
                let shared = found.next().flatten();
                let scoped = pair.scoped.and_then(|_| found.next().flatten());
                scoped.or(shared)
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
        let kind = kind.as_str();
        let fetch = match hits {
            _ if self.directives.skip_read => ResponseCacheFetch::Bypass,
            0 => ResponseCacheFetch::Miss,
            _ if hits == lookups => ResponseCacheFetch::Hit,
            _ => ResponseCacheFetch::PartialHit,
        };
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
    /// client header merge. `hints` come from [`Self::root_hints`] or [`Self::entity_hints`].
    /// `entries` is how many entries the response would make, counted when none are written.
    pub fn decide(
        &self,
        subgraph_name: &str,
        had_credentials: bool,
        response: &SubgraphResponse,
        hints: Option<HintSummary>,
        entries: usize,
    ) -> StoreDecision {
        let policy = self.cache.policies.get(subgraph_name);
        let decision = cache_control::decide(&StoreInput {
            status: response.status,
            response_headers: response.headers.as_deref(),
            had_credentials,
            fallback_ttl: policy.fallback_ttl,
            key_headers: &policy.key_headers,
            hints,
        });
        let not_stored = match decision.refused {
            _ if !self.writes() => Some(ResponseCacheWrite::Bypass),
            refused => refused,
        };
        if let Some(reason) = not_stored {
            self.record_not_stored(subgraph_name, reason, entries as u64);
        }
        decision
    }

    /// The fetch's `@cacheControl` hints, compiled once per plan. `None` when the supergraph
    /// doesn't link the spec, the subgraph doesn't use it, or the operation doesn't parse.
    pub fn fetch_hints<'o>(
        &self,
        plans: &'o FetchCachePlans,
        subgraph_name: &str,
        operation: &SubgraphFetchOperation,
        metadata: &SchemaMetadata,
    ) -> Option<&'o FetchHints> {
        let hints = self.hints?.subgraph(subgraph_name)?;
        let missing_max_age = self.cache.policies.get(subgraph_name).missing_max_age;
        plans
            .hints
            .get_or_init(|| {
                FetchHints::compile(&operation.document_str, metadata, hints, missing_max_age)
            })
            .as_ref()
    }

    /// A root fetch's hints, for [`Self::decide`].
    pub fn root_hints(fetch: Option<&FetchHints>) -> Option<HintSummary> {
        fetch.map(|fetch| HintSummary::of([fetch.root()]))
    }

    /// An entity fetch's hints together, one per entity of `keys`, for [`Self::decide`].
    pub fn entity_hints(
        fetch: Option<&FetchHints>,
        keys: &[Option<CacheKeyPair>],
    ) -> Option<HintSummary> {
        let fetch = fetch?;
        Some(HintSummary::of(
            keys.iter()
                .flatten()
                .map(|pair| fetch.entity(&pair.type_name)),
        ))
    }

    /// Whether anything of this request is stored. False under the client's `no-store`.
    pub fn writes(&self) -> bool {
        !self.directives.skip_write
    }

    /// Whether a response with this decision gets stored, so tags are only built for those.
    pub fn will_store(&self, decision: &StoreDecision) -> bool {
        self.writes() && decision.store.is_some()
    }

    /// A root entry's tags: `found` (the entities and cache tags in its data) plus its
    /// subgraph and root type, so `kind: type` with `Query` removes it, like the CDN label says.
    pub fn root_entry_tags(
        &self,
        subgraph_name: &str,
        miss: &RootMiss,
        found: Result<Vec<Tag>, UnmatchedTags>,
    ) -> Result<Vec<Tag>, UnmatchedTags> {
        let mut tags = found?;
        let subgraph: Arc<str> = subgraph_name.into();
        tags.push(Tag::Type {
            subgraph: Arc::clone(&subgraph),
            type_name: Arc::clone(&miss.key.type_name),
        });
        tags.push(Tag::Subgraph(subgraph));
        Ok(tags)
    }

    /// Stores a root fetch's data. Called before output rewrites change it. `tags` come from
    /// `root_entry_tags`, `fetch` from [`Self::fetch_hints`].
    pub fn store_root(
        &self,
        subgraph_name: &str,
        miss: &RootMiss,
        decision: &StoreDecision,
        fetch: Option<&FetchHints>,
        response: &SubgraphResponse,
        tags: Result<Vec<Tag>, UnmatchedTags>,
    ) {
        if !self.writes() {
            return;
        }
        let Some(store) = decision.store.as_ref() else {
            return;
        };
        let max_age = fetch.and_then(|fetch| fetch.root().max_age);
        let Some(lifetime) = store.lifetime(max_age) else {
            self.record_not_stored(subgraph_name, no_lifetime(store, max_age), 1);
            return;
        };
        let Ok(tags) = tags else {
            self.unmatched_tags(subgraph_name, 1);
            return;
        };
        if response
            .errors
            .as_ref()
            .is_some_and(|errors| !errors.is_empty())
        {
            self.record_not_stored(subgraph_name, ResponseCacheWrite::Errors, 1);
            return;
        }
        let mut body = BytesMut::from(&b"{\"data\":"[..]);
        let mut writer = (&mut body).writer();
        if sonic_rs::to_writer(&mut writer, &response.data).is_err() {
            return;
        }
        body.put_u8(b'}');
        let cache_tags = self.cdn_cache_tags(&tags);
        let Some(entry) = new_entry(
            &miss.key,
            lifetime,
            decision.private,
            body.freeze(),
            tags,
            cache_tags,
        ) else {
            self.record_not_stored(subgraph_name, ResponseCacheWrite::PrivateWithoutScope, 1);
            return;
        };
        self.spawn_write(subgraph_name, vec![entry]);
    }

    /// The cache tags to keep on an entry, for its hits' CDN header. Kept with the header off
    /// too, so entries stored before it was turned on still list them.
    fn cdn_cache_tags(&self, tags: &[Tag]) -> Vec<String> {
        cache_tag_strings(tags)
    }

    /// Stores the entities of an `_entities` response. Called right after the entities are
    /// taken out of the response, before output rewrites and the merge move them. `tags` come
    /// from the miss, `fetch` from [`Self::fetch_hints`]. Each entity gets its own
    /// lifetime from its type's hints.
    #[allow(clippy::too_many_arguments)]
    pub fn store_entities(
        &self,
        subgraph_name: &str,
        keys: &[Option<CacheKeyPair>],
        decision: &StoreDecision,
        fetch: Option<&FetchHints>,
        errors: Option<&[GraphQLError]>,
        entities: &[Value],
        tags: Vec<Result<Vec<Tag>, UnmatchedTags>>,
    ) {
        let Some(store) = decision.store.as_ref().filter(|_| self.writes()) else {
            return;
        };
        let Some(storable) = errors::storable_entities(errors, entities, keys.len()) else {
            debug!(
                target: targets::CORE,
                subgraph = subgraph_name,
                "entities not cached: errors that point to no entity, or a length mismatch"
            );
            let keyed = keys.iter().flatten().count();
            self.record_not_stored(subgraph_name, ResponseCacheWrite::Errors, keyed as u64);
            return;
        };
        let mut entries = Vec::new();
        let mut unmatched = 0;
        // entries not written, by reason, counted once at the end
        let mut skipped: SmallVec<[(ResponseCacheWrite, u64); 4]> = SmallVec::new();
        let mut skip = |reason| match skipped.iter_mut().find(|(known, _)| *known == reason) {
            Some((_, count)) => *count += 1,
            None => skipped.push((reason, 1)),
        };
        for (((entity, key), storable), tags) in entities.iter().zip(keys).zip(storable).zip(tags) {
            let Some(pair) = key.as_ref() else {
                continue;
            };
            if !storable {
                skip(ResponseCacheWrite::Errors);
                continue;
            }
            let hint = fetch.map_or(Hint::default(), |fetch| fetch.entity(&pair.type_name));
            let Some(lifetime) = store.lifetime(hint.max_age) else {
                skip(no_lifetime(store, hint.max_age));
                continue;
            };
            let Ok(tags) = tags else {
                unmatched += 1;
                continue;
            };
            let Ok(body) = sonic_rs::to_vec(entity) else {
                continue;
            };
            let cache_tags = self.cdn_cache_tags(&tags);
            match new_entry(
                pair,
                lifetime,
                decision.header_private || hint.private,
                Bytes::from(body),
                tags,
                cache_tags,
            ) {
                Some(entry) => entries.push(entry),
                None => skip(ResponseCacheWrite::PrivateWithoutScope),
            }
        }
        for (reason, count) in skipped {
            self.record_not_stored(subgraph_name, reason, count);
        }
        self.unmatched_tags(subgraph_name, unmatched);
        self.spawn_write(subgraph_name, entries);
    }

    fn unmatched_tags(&self, subgraph_name: &str, count: u64) {
        if count > 0 {
            debug!(
                target: targets::CORE,
                subgraph = subgraph_name,
                count,
                "entries not cached: their cache tags couldn't be matched or built"
            );
        }
        self.record_not_stored(subgraph_name, ResponseCacheWrite::UnmatchedTags, count);
    }

    /// Drops entries over `max_entry_size`, and all of them when the request is older than
    /// [`MAX_WRITE_AGE_MS`], then writes the rest on a spawned task. The client response never
    /// waits for it.
    fn spawn_write(&self, subgraph_name: &str, mut entries: Vec<NewEntry>) {
        let max = self.cache.max_entry_size;
        let before = entries.len();
        entries.retain(|entry| entry.entry.body.len() <= max);
        // only the tags the subgraph's indexes take are stored
        let indexes = self.cache.indexes(subgraph_name);
        for entry in &mut entries {
            entry.tags.retain(|tag| indexes.covers(tag));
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
            return;
        }
        let metrics = self.cache.metrics.clone();
        let store = Arc::clone(&self.cache.store);
        let last_warning = Arc::clone(&self.cache.last_warning);
        let supergraph = self.supergraph.to_string();
        let subgraph_name = subgraph_name.to_string();
        tokio::spawn(async move {
            let count = entries.len() as u64;
            let started = Instant::now();
            let written = store.write(&subgraph_name, entries, lookup_started).await;
            metrics.record_store_duration(
                ResponseCacheOperation::Write,
                if written.is_ok() {
                    ResponseCacheStoreResult::Ok
                } else {
                    ResponseCacheStoreResult::Error
                },
                started.elapsed().as_secs_f64(),
            );
            let result = match written {
                Ok(()) => ResponseCacheWrite::Stored,
                Err(error) => {
                    store_failure(
                        &last_warning,
                        store.backend(),
                        ResponseCacheOperation::Write,
                        &subgraph_name,
                        &error,
                    );
                    ResponseCacheWrite::Failed
                }
            };
            metrics.record_writes(&supergraph, &subgraph_name, result, count);
        });
    }
}

/// Why a storable response gave an entry no lifetime: none to give (a `maxAge` of 0
/// included), or its `Age` used it up.
fn no_lifetime(store: &cache_control::Storable, max_age: Option<u32>) -> ResponseCacheWrite {
    if max_age == Some(0) || (store.header_ttl.is_none() && max_age.is_none()) {
        ResponseCacheWrite::NoLifetime
    } else {
        ResponseCacheWrite::Expired
    }
}

/// The entry for a response, under the shared key, or the scoped one when it's private.
/// `None` for a private response without a scope id.
fn new_entry(
    pair: &CacheKeyPair,
    lifetime: Lifetime,
    private: bool,
    body: Bytes,
    mut tags: Vec<Tag>,
    cache_tags: Vec<String>,
) -> Option<NewEntry> {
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
                cache_tags: CacheTags::new(cache_tags),
            },
            body,
        },
    })
}

/// The cache tags among `tags`, as the CDN header lists them.
pub fn cache_tag_strings(tags: &[Tag]) -> Vec<String> {
    tags.iter()
        .filter_map(|tag| match tag {
            Tag::CacheTag { tag, .. } => Some(tag.to_string()),
            _ => None,
        })
        .collect()
}

/// What a job carries for the response cache. `M` is [`RootMiss`] or [`EntityMiss`].
pub enum JobCache<M> {
    /// A miss: what's needed to store the response.
    Miss(M),
    /// A hit: only what the CDN cache tag header needs.
    Hit(HitLabels),
}

pub struct HitLabels {
    pub type_names: Vec<Arc<str>>,
    /// The cache tags the hit entries were stored with.
    pub cache_tags: Vec<String>,
}

impl HitLabels {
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
        // entities of one type mostly share their tags, and the header dedups them anyway,
        // so each is cloned once
        let mut seen = AHashSet::default();
        let mut cache_tags = Vec::new();
        let mut last = None;
        for tag in entries
            .into_iter()
            .flat_map(|entry| entry.meta.cache_tags.iter())
        {
            if last != Some(tag) && seen.insert(tag) {
                cache_tags.push(tag.to_owned());
            }
            last = Some(tag);
        }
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
    let entries = || lists.iter().flat_map(|(_, entries)| entries.iter());
    let now = now_millis();
    let cache_control =
        cache_control::merged_header(entries().map(|entry| entry.aged_cache_control(now)))?;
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
    use super::*;
    use crate::executor::headers::cache_control::CacheControl;
    use ntex::http::header::{HeaderName, HeaderValue as NtexHeaderValue};

    const TEST_TTL: Duration = Duration::from_secs(60);

    #[test]
    fn a_zero_max_age_is_no_lifetime_not_expired() {
        let store = |header_ttl, age| cache_control::Storable {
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
        assert!(new_entry(&pair, lifetime(), true, Bytes::new(), vec![], vec![]).is_none());
        let scoped = CacheKeyPair {
            scoped: Some([2; 32]),
            scope: key::ScopeId::new("user-1"),
            ..pair
        };
        let entry = new_entry(&scoped, lifetime(), true, Bytes::new(), vec![], vec![]).unwrap();
        assert_eq!(entry.digest, [2; 32]);
        assert!(entry.scoped);
        // a private entry is indexed by its scope, so `kind: scope` finds it
        assert_eq!(
            entry.tags,
            vec![Tag::Scope(key::ScopeId::new("user-1").unwrap().0)]
        );
    }

    #[tokio::test]
    async fn entries_the_caller_cant_use_count_as_misses() {
        use crate::{
            executor::execution::client_request_details::{JwtRequestDetails, OperationDetails},
            query_planner::state::supergraph_state::OperationKind,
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
            url: &"http://example.com".parse().unwrap(),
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
        let entry = new_entry(&pair, lifetime, false, Bytes::new(), vec![], vec![]);
        cache
            .cache
            .store()
            .write("products", entry.into_iter().collect(), now_millis())
            .await
            .unwrap();

        // found, but the caller couldn't build a response from it and asked the subgraph
        assert!(request.lookup("products", &[&pair]).await[0].is_some());
        request.record_hits("products", FetchKind::Root, 1, 0);
        assert_eq!(request.debug_status(), Some("hive-router; fwd=uri-miss"));
        request.lookup("products", &[&pair]).await;
        request.record_hits("products", FetchKind::Root, 1, 1);
        assert_eq!(
            request.debug_status(),
            Some("hive-router; fwd=uri-miss; detail=partial")
        );
    }

    fn hit(cache_control: CacheControl, ttl_secs: u64, private: bool) -> CachedEntry {
        let now = now_millis();
        CachedEntry {
            meta: EntryMeta {
                stored_at: now,
                expires_at: now + ttl_secs * 1000,
                age: 0,
                cache_control,
                from_fallback: false,
                private,
                cache_tags: CacheTags::default(),
            },
            body: Bytes::from_static(br#"{"upc":"1"}"#),
        }
    }

    #[test]
    fn entity_hits_merge_every_entrys_header() {
        let header = |entries: &[&CachedEntry]| {
            let response = entity_hits_response(&[("_entities", entries)], None).unwrap();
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
