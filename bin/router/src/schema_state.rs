use crate::background_tasks::{BackgroundTask, BackgroundTasksManager};
use crate::cache_state::build_cache;
use crate::config::telemetry::hive::{is_slug_target_ref, is_uuid_target_ref, HiveTelemetryConfig};
use crate::config::{
    cache::SupergraphCacheConfig, subscriptions::SubscriptionProtocol,
    supergraph::SupergraphSource, traffic_shaping::WebSocketExecuteMode, HiveRouterConfig,
};
use crate::executor::execution::operation_name::OperationNameForwardConfig;
use crate::executor::executors::http_callback::{
    CallbackFailure, CallbackMessage, CallbackSubscriptionsMap,
};
use crate::executor::introspection::schema::SchemaWithMetadata;
use crate::executor::{
    execution::error_masking::ErrorMaskingRuntime,
    executors::{
        error::SubgraphExecutorError,
        event_provider::EventProviders,
        map::{HttpCallbackRuntimeConfig, LocalSubgraphBuildContext},
    },
    hooks::on_supergraph_load::{
        OnSupergraphLoadEndHookPayload, OnSupergraphLoadStartHookPayload, Supergraph,
        SupergraphBuildError, SupergraphOptions, SupergraphSnapshot,
    },
    plugin_trait::{EndControlFlow, RouterPluginBoxed, StartControlFlow},
    SubgraphExecutorMap,
};
use crate::pipeline::active_subscriptions::ActiveSubscriptions;
use crate::pipeline::authorization::metadata::AuthorizationMetadata;
use crate::pipeline::query_plan::PlannedQuery;
use crate::query_planner::{
    connectors::{mapping::Selection, Connector, Source},
    consumer_schema::ConsumerSchema,
    utils::parsing::safe_parse_schema,
};
use crate::storage::StorageManager;
use crate::telemetry::logging::{summary, targets};
use crate::telemetry::utils::resolve_value_or_expression;
use crate::telemetry::{metrics::Metrics, TelemetryContext};
use arc_swap::ArcSwap;
use async_trait::async_trait;
use dashmap::DashMap;
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use graphql_tools::validation::utils::ValidationError;
use hive_console_sdk::agent::usage_agent::UsageAgent;
use http::Uri;
use moka::future::Cache;
use ntex::web::HttpRequest;
use std::collections::hash_map;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, trace, warn};

use crate::executor::headers::{
    compile::compile_headers_plan, errors::HeaderRuleCompileError, plan::HeaderRulesPlan,
};

use crate::{
    pipeline::authorization::user_auth_context::AuthorizationMetadataError,
    pipeline::demand_control::runtime::DemandControlRuntime,
    pipeline::normalize::GraphQLNormalizationPayload,
    pipeline::persisted_documents::{
        resolve::PersistedDocumentResolverError, PersistedDocumentsBackgroundTaskController,
        PersistedDocumentsRuntime,
    },
    pipeline::progressive_override::{OverrideLabelsCompileError, OverrideLabelsEvaluator},
    pipeline::usage_reporting::{
        init_hive_usage_agent, HiveUsageReportingBackgroundTaskController, UsageReportingError,
    },
    supergraph::{
        base::{LoadSupergraphError, ReloadSupergraphResult, SupergraphLoader},
        resolve_from_config,
    },
};

pub const DEFAULT_SUPERGRAPH_NAME: &str = "default";

#[derive(Debug, thiserror::Error)]
pub enum RouterSupergraphRuntimeError {
    #[error(transparent)]
    ExecutorInitError(#[from] SubgraphExecutorError),
    #[error(transparent)]
    ConnectorInitError(Box<dyn std::error::Error + Send + Sync>),
    #[error(transparent)]
    AuthorizationMetadataError(#[from] AuthorizationMetadataError),
    #[error(transparent)]
    HeaderRuleCompileError(#[from] HeaderRuleCompileError),
    #[error(transparent)]
    OverrideLabelsCompileError(#[from] OverrideLabelsCompileError),
    #[error(transparent)]
    UsageReportingError(#[from] UsageReportingError),
    #[error(transparent)]
    PersistedDocumentsError(#[from] PersistedDocumentResolverError),
    #[error("Persisted-document selectors are incompatible with GraphQL endpoint '{0}'")]
    PersistedDocumentsEndpoint(String),
    #[error("Hive tracing is enabled but no target was provided")]
    HiveTargetMissing,
    #[error("Invalid Hive Tracing target format: '{0}'. It must be either in slug format '$organizationSlug/$projectSlug/$targetSlug' or UUID format 'a0f4c605-6541-4350-8cfe-b31f21a4bf80'")]
    InvalidHiveTargetFormat(String),
    #[error("Queries and mutations to these subgraphs go over WebSocket (`traffic_shaping` `websocket.execute_mode: websocket`), which a router that runs in-process doesn't support yet: {0}")]
    WebSocketExecutionInProcess(String),
}

/// Router state derived from a supergraph and router configuration: subgraph executors,
/// operation-name forwarding, authorization metadata, and schema-aware caches. The planner,
/// public schema, and plugin-relevant schema metadata live in [`SupergraphSnapshot`] instead.
///
/// This type retains neither the [`Supergraph`] owner nor its snapshot. Requests and streams carry
/// the snapshot separately for schema access and retirement checks.
///
/// Authorization metadata is schema-derived in what it consumes, but it is only ever read by the
/// router's authorization pipeline (which also depends on router configuration), and plugins
/// constructing a [`Supergraph`] never need it. It is therefore built here with the rest of the
/// router runtime rather than in the executor crate.
///
/// The runtime also holds the schema-dependent caches for validation, normalization, planning,
/// and demand-control formulas. Evicting the runtime drops those caches once active users release it.
pub struct RouterSupergraphRuntime {
    pub subgraph_executor_map: Arc<SubgraphExecutorMap>,
    pub operation_name_forward_config: Arc<OperationNameForwardConfig>,
    pub headers_plan: Arc<HeaderRulesPlan>,
    pub override_labels_evaluator: OverrideLabelsEvaluator,
    pub error_masking: Arc<Option<ErrorMaskingRuntime>>,
    pub hive_usage_agent: Option<UsageAgent>,
    pub persisted_documents: PersistedDocumentsRuntime,
    pub authorization: AuthorizationMetadata,
    pub validate_cache: Cache<u64, Arc<Vec<ValidationError>>>,
    pub normalize_cache: Cache<u64, Arc<GraphQLNormalizationPayload>>,
    pub plan_cache: Cache<u128, PlannedQuery>,
    pub demand_control_runtime: Option<DemandControlRuntime>,
    /// Controls background work belonging to this selected supergraph runtime.
    ///
    /// Persisted-document reloaders and the Hive usage-reporting agent receive clones of this
    /// token. It must remain active while any configured owner, runtime-cache entry, request,
    /// WebSocket, or subscription retains this runtime, even if the supergraph snapshot has been
    /// retired or its cache entry has been evicted. Cancelling earlier could stop manifest updates
    /// or discard usage reports for in-flight operations still using this exact schema generation.
    ///
    /// The token is therefore cancelled only when runtime construction fails or the final runtime
    /// reference is dropped. The specialized background-task groups observe cancellation, remove
    /// this runtime's workers promptly, and explicitly flush Hive reports before its worker exits.
    supergraph_lifetime: CancellationToken,
}

/// Returns the request and response namespaces whose headers are read without naming a header.
fn unnamed_header_namespaces(
    connector: &Connector,
    source: Option<&Source>,
    base_url: bool,
) -> HashSet<&'static str> {
    let source = source.filter(|_| connector.http.is_some());
    let errors = source
        .and_then(|source| source.errors.as_ref())
        .into_iter()
        .chain(connector.errors.as_ref())
        .flat_map(|errors| errors.message.iter().chain(&errors.extensions));
    connector
        .request_selections(source.map(|source| &source.http), base_url)
        .chain(
            connector
                .is_success
                .as_ref()
                .or_else(|| source?.is_success.as_ref()),
        )
        .chain(errors)
        .flat_map(Selection::variable_paths)
        .filter_map(
            |path| match (path.variable.as_str(), path.path.as_slice()) {
                ("request", [key]) if key == "headers" => Some("request"),
                ("response", [key]) if key == "headers" => Some("response"),
                _ => None,
            },
        )
        .collect()
}

/// Warns about configuration for subgraphs absent from the selected snapshot instead of failing
/// runtime construction.
///
/// The configuration and supergraph can be deployed on different schedules. An entry may be added
/// before its subgraph appears, kept while that subgraph is temporarily removed, or shared by
/// plugin-owned supergraph variants with different subgraph sets. The router historically accepted
/// these dormant entries, so making them errors here would turn an otherwise valid schema reload or
/// variant selection into an outage and would be a backwards-incompatible validation change.
///
/// Runtime construction is still the right place to report them because this is where the concrete
/// selected snapshot is known. A warning catches misspellings and stale entries while preserving
/// rolling deployment and plugin-variant use cases. The absent entry has no matching executor in
/// this snapshot and therefore cannot affect one of its subgraphs. If strict validation is ever
/// needed, it should be introduced as an explicit opt-in policy rather than changing this tolerant
/// behavior for every existing configuration.
fn warn_unknown_subgraphs<'a>(
    setting: &str,
    known: &HashSet<&str>,
    names: impl IntoIterator<Item = &'a String>,
) {
    for name in names {
        if !known.contains(name.as_str()) {
            warn!(
                target: targets::SUPERGRAPH,
                setting,
                subgraph = name,
                "configuration refers to a subgraph absent from the selected supergraph"
            );
        }
    }
}

/// Refuses a supergraph that sends queries and mutations to a subgraph over WebSocket.
///
/// The WebSocket executor spawns its connection on the ntex runtime. An in-process operation
/// runs on the caller's runtime, where that panics.
///
/// This resolves each subgraph of the supergraph the way the executor does when it picks a
/// transport (see `SubgraphExecutorMap::execute`), so settings the executor never picks are
/// accepted: an execute mode no subgraph ends up with, and a subgraph that overrides it with
/// `http`. `reuse_existing` is accepted too. It only joins a connection a subscription
/// opened, and in-process subscriptions are refused before they reach a subgraph.
fn reject_websocket_execution(
    snapshot: &SupergraphSnapshot,
) -> Result<(), RouterSupergraphRuntimeError> {
    let options = &snapshot.options;
    let connectors = snapshot.planner.connectors.as_deref();
    // stays unallocated when there's nothing to report
    let mut over_websocket: Vec<&str> = snapshot
        .planner
        .supergraph()
        .subgraph_endpoint_map
        .keys()
        .map(String::as_str)
        .filter(|subgraph| !connectors.is_some_and(|defs| defs.synthetic.contains_key(*subgraph)))
        .filter(|subgraph| {
            options.subscriptions.get_protocol_for_subgraph(subgraph)
                == SubscriptionProtocol::WebSocket
                && options.traffic_shaping.websocket_execute_mode(subgraph)
                    == WebSocketExecuteMode::Websocket
        })
        .collect();
    if over_websocket.is_empty() {
        return Ok(());
    }

    over_websocket.sort_unstable();
    Err(RouterSupergraphRuntimeError::WebSocketExecutionInProcess(
        over_websocket.join(", "),
    ))
}

impl RouterSupergraphRuntime {
    pub async fn build(
        snapshot: &SupergraphSnapshot,
        context: &RouterSupergraphRuntimeContext,
    ) -> Result<Self, RouterSupergraphRuntimeError> {
        // first, before anything is set up for a supergraph that won't be used
        if context.in_process {
            reject_websocket_execution(snapshot)?;
        }

        let connectors = snapshot.planner.connectors.as_deref();
        let mut known_subgraphs: HashSet<_> = snapshot
            .planner
            .supergraph()
            .subgraph_endpoint_map
            .keys()
            .map(String::as_str)
            .collect();
        let options = &snapshot.options;
        let connector_subgraphs: HashSet<_> = connectors
            .into_iter()
            .flat_map(|defs| defs.graphs.values())
            .map(|graph| graph.subgraph.as_str())
            .collect();
        let transport_subgraphs = options
            .traffic_shaping
            .subgraphs
            .keys()
            .map(|name| {
                (
                    "traffic_shaping.subgraphs",
                    Some("traffic_shaping.connector.sources"),
                    name,
                )
            })
            .chain(options.override_subgraph_urls.subgraphs.keys().map(|name| {
                (
                    "override_subgraph_urls.subgraphs",
                    Some("connectors.sources"),
                    name,
                )
            }))
            .chain(
                options
                    .headers
                    .subgraphs
                    .iter()
                    .flat_map(HashMap::keys)
                    .map(|name| ("headers.subgraphs", Some("headers.connector"), name)),
            )
            .chain(
                options
                    .subscriptions
                    .callback_subgraphs
                    .iter()
                    .map(|name| ("subscriptions.callback.subgraphs", None, name)),
            )
            .chain(
                options
                    .subscriptions
                    .websocket
                    .iter()
                    .flat_map(|websocket| websocket.subgraphs.keys())
                    .map(|name| ("subscriptions.websocket.subgraphs", None, name)),
            );
        for (setting, connector_setting, name) in transport_subgraphs {
            let synthetic = connectors.is_some_and(|defs| defs.synthetic.contains_key(name));
            if synthetic || connector_subgraphs.contains(name.as_str()) {
                warn!(
                    target: targets::SUPERGRAPH,
                    setting,
                    subgraph = name,
                    connector_setting,
                    graphql_transport_applies = !synthetic && known_subgraphs.contains(name.as_str()),
                    "GraphQL transport configuration does not apply to connectors"
                );
            } else {
                warn_unknown_subgraphs(setting, &known_subgraphs, [name]);
            }
        }
        let declared_sources: HashSet<_> = connectors
            .into_iter()
            .flat_map(|defs| defs.graphs.values())
            .flat_map(|graph| {
                graph
                    .sources
                    .keys()
                    .map(|name| format!("{}.{name}", graph.subgraph))
            })
            .collect();
        let configured_sources = options
            .connectors
            .sources
            .0
            .keys()
            .map(|key| ("connectors.sources", key))
            .chain(
                options
                    .headers
                    .connector
                    .sources
                    .0
                    .keys()
                    .map(|key| ("headers.connector.sources", key)),
            )
            .chain(
                options
                    .connector_limits
                    .sources
                    .0
                    .keys()
                    .map(|key| ("limits.connector.sources", key)),
            )
            .chain(
                options
                    .traffic_shaping
                    .connector
                    .sources
                    .0
                    .keys()
                    .map(|key| ("traffic_shaping.connector.sources", key)),
            );
        for (setting, key) in configured_sources {
            if !declared_sources.contains(key) {
                warn!(target: targets::SUPERGRAPH, setting, source_key = key, "configuration refers to a connector source absent from the selected supergraph");
            }
        }
        if let Some(defs) = connectors {
            for synthetic in defs.synthetic.values() {
                let Some(graph) = defs.graphs.get(&synthetic.origin_graph) else {
                    continue;
                };
                let Some(connector) = graph.connectors.get(synthetic.connector_index) else {
                    continue;
                };
                let source = connector
                    .source
                    .as_ref()
                    .and_then(|name| graph.sources.get(name))
                    .map(Arc::as_ref);
                let has_override_url = source.is_some_and(|source| {
                    options
                        .connectors
                        .sources
                        .0
                        .get(&format!("{}.{}", synthetic.origin_name, source.name))
                        .is_some_and(|config| config.override_url.is_some())
                });
                let namespaces = unnamed_header_namespaces(connector, source, !has_override_url);
                let headers = match (
                    namespaces.contains("request"),
                    namespaces.contains("response"),
                ) {
                    (true, true) => "request and response",
                    (true, false) => "request",
                    (false, true) => "response",
                    (false, false) => continue,
                };
                warn!(
                    target: targets::SUPERGRAPH,
                    subgraph = %synthetic.origin_name,
                    coordinate = %synthetic.coordinate,
                    headers,
                    "connector mapping reads headers with a computed key"
                );
            }
        }
        let demand_control_subgraphs = options.demand_control.iter().flat_map(|demand_control| {
            demand_control
                .default_list_size
                .subgraphs
                .iter()
                .flat_map(HashMap::keys)
                .map(|name| ("demand_control.default_list_size.subgraphs", name))
                .chain(
                    demand_control
                        .subgraphs_budget
                        .subgraphs
                        .iter()
                        .flat_map(HashMap::keys)
                        .map(|name| ("demand_control.subgraphs_budget.subgraphs", name)),
                )
        });
        for (setting, name) in demand_control_subgraphs {
            if known_subgraphs.contains(name.as_str()) {
                continue;
            }
            if connector_subgraphs.contains(name.as_str()) {
                warn!(
                    target: targets::SUPERGRAPH,
                    setting,
                    subgraph = name,
                    "demand control configuration does not apply to connector fetches"
                );
            } else {
                warn_unknown_subgraphs(setting, &known_subgraphs, [name]);
            }
        }
        if let Some(error_masking) = snapshot.options.error_masking.subgraphs.as_ref() {
            known_subgraphs.extend(connector_subgraphs);
            warn_unknown_subgraphs(
                "error_masking.subgraphs",
                &known_subgraphs,
                error_masking.keys(),
            );
        }

        let endpoints = snapshot
            .planner
            .supergraph()
            .subgraph_endpoint_map
            .iter()
            .filter(|(name, _)| {
                !connectors.is_some_and(|defs| defs.synthetic.contains_key(*name))
                    && !snapshot.planner.events.graphs.contains_key(*name)
            });
        let mut subgraph_executor_map = SubgraphExecutorMap::from_http_endpoint_map(
            endpoints,
            snapshot.options.traffic_shaping.clone(),
            snapshot.options.override_subgraph_urls.clone(),
            snapshot.options.subscriptions.clone(),
            context.callback.clone(),
            context.telemetry.clone(),
            context.callback_subscriptions.clone(),
        )?;
        if connectors.is_some_and(|defs| !defs.synthetic.is_empty())
            || !snapshot.planner.events.graphs.is_empty()
        {
            // connectors map @inaccessible fields too, so they need types from the unpruned supergraph
            let schema = Arc::new(
                ConsumerSchema::from(snapshot.supergraph_schema.clone()).schema_metadata(),
            );
            subgraph_executor_map
                .register_local_subgraphs(LocalSubgraphBuildContext {
                    event_providers: &context.event_providers,
                    planner: &snapshot.planner,
                    schema: &schema,
                    document: &snapshot.supergraph_schema,
                    options: &snapshot.options,
                })
                .map_err(|err| RouterSupergraphRuntimeError::ConnectorInitError(Box::new(err)))?;
        }
        let subgraph_executor_map = Arc::new(subgraph_executor_map);
        let operation_name_forward_config = Arc::new(OperationNameForwardConfig::new(
            &snapshot.options.traffic_shaping,
            snapshot.planner.supergraph().known_subgraphs.values(),
        ));
        let authorization =
            AuthorizationMetadata::build(snapshot.planner.supergraph(), &snapshot.metadata)?;
        let demand_control_runtime = DemandControlRuntime::from_config(
            snapshot.options.demand_control.as_ref(),
            context.telemetry.metrics.clone(),
        );
        if let Some(target) = snapshot.options.hive_target.as_deref() {
            if !is_uuid_target_ref(target) && !is_slug_target_ref(target) {
                return Err(RouterSupergraphRuntimeError::InvalidHiveTargetFormat(
                    target.to_string(),
                ));
            }
        } else if context
            .hive
            .as_ref()
            .is_some_and(|hive| hive.tracing.enabled)
        {
            return Err(RouterSupergraphRuntimeError::HiveTargetMissing);
        }
        let supergraph_lifetime = CancellationToken::new();
        let maybe_runtime: Result<Self, RouterSupergraphRuntimeError> = async {
            let persisted_documents = PersistedDocumentsRuntime::init(
                &snapshot.options.persisted_documents,
                &context.graphql_endpoint,
                &context.persisted_documents_background_tasks,
                supergraph_lifetime.clone(),
                &context.storage_manager,
            )
            .await?;
            if !persisted_documents.supports_graphql_endpoint(&context.graphql_endpoint) {
                return Err(RouterSupergraphRuntimeError::PersistedDocumentsEndpoint(
                    context.graphql_endpoint.clone(),
                ));
            }
            let hive_usage_agent = context
                .hive
                .as_ref()
                .filter(|hive| hive.usage_reporting.enabled)
                .map(|hive| {
                    init_hive_usage_agent(
                        &context.hive_usage_reporting_background_tasks,
                        supergraph_lifetime.clone(),
                        hive,
                        snapshot.options.hive_target.as_deref(),
                    )
                })
                .transpose()?;
            Ok(Self {
                subgraph_executor_map,
                operation_name_forward_config,
                headers_plan: Arc::new(compile_headers_plan(
                    &snapshot.options.headers,
                    Some(&snapshot.planner),
                )?),
                override_labels_evaluator: OverrideLabelsEvaluator::from_config(
                    &snapshot.options.override_labels,
                )?,
                error_masking: Arc::new(ErrorMaskingRuntime::compile_from_config(
                    &snapshot.options.error_masking,
                )),
                hive_usage_agent,
                persisted_documents,
                authorization,
                validate_cache: build_cache(
                    &snapshot
                        .options
                        .cache
                        .validation
                        .resolve(&context.cache.validation),
                ),
                normalize_cache: build_cache(
                    &snapshot
                        .options
                        .cache
                        .normalization
                        .resolve(&context.cache.normalization),
                ),
                plan_cache: build_cache(
                    &snapshot
                        .options
                        .cache
                        .query_plans
                        .resolve(&context.cache.query_plans),
                ),
                demand_control_runtime,
                supergraph_lifetime: supergraph_lifetime.clone(),
            })
        }
        .await;
        if maybe_runtime.is_err() {
            // cancel workers that may have been registered before runtime construction failed
            supergraph_lifetime.cancel();
        }
        maybe_runtime
    }
}

impl Drop for RouterSupergraphRuntime {
    fn drop(&mut self) {
        // this is the final runtime reference, so no operation can add more reports or use its resolver
        self.supergraph_lifetime.cancel();
    }
}

pub struct RouterSupergraphRuntimeContext {
    event_providers: EventProviders,
    telemetry: Arc<TelemetryContext>,
    /// Cache limits every supergraph runtime starts from.
    /// A plugin variant can override each of these through `SupergraphOptions::cache`.
    cache: SupergraphCacheConfig,
    callback_subscriptions: CallbackSubscriptionsMap,
    callback: Option<HttpCallbackRuntimeConfig>,
    persisted_documents_background_tasks: PersistedDocumentsBackgroundTaskController,
    hive_usage_reporting_background_tasks: HiveUsageReportingBackgroundTaskController,
    hive: Option<HiveTelemetryConfig>,
    storage_manager: Arc<StorageManager>,
    graphql_endpoint: String,
    /// The router is embedded in an application, and operations run on the application's
    /// runtime, not on ntex's. A supergraph that needs the ntex runtime to run an operation
    /// is refused when its runtime is built.
    in_process: bool,
}

/// One selected supergraph for a request: the schema snapshot plus the router runtime built for
/// it. Either resolved from a plugin-selected snapshot (lazily, via the runtime cache) or from
/// the router's configured default (built eagerly before publication).
#[derive(Clone)]
pub struct SelectedSupergraph {
    pub snapshot: SupergraphSnapshot,
    pub runtime: Arc<RouterSupergraphRuntime>,
}

/// The current configured supergraph (from the router config): the owner handle (kept alive only
/// by this slot and whatever schema-load hooks may be holding onto during a reload), its snapshot,
/// and its eagerly built runtime, published together as one atomic value so a request can never
/// observe a mismatched generation.
struct ConfiguredSupergraph {
    // retained only so it stays alive while it is the current configured value. dropping it
    // on the next successful reload publishes retirement, terminates its subscriptions, and
    // lets the runtime and its caches be cleaned up once in-flight users release them
    _owner: Arc<Supergraph>,
    snapshot: SupergraphSnapshot,
    runtime: Arc<RouterSupergraphRuntime>,
}

impl SelectedSupergraph {
    fn record_selection(&self) {
        summary::record(|s| s.set_supergraph_name(&self.snapshot.name));
    }
}

impl From<&ConfiguredSupergraph> for SelectedSupergraph {
    fn from(configured: &ConfiguredSupergraph) -> Self {
        SelectedSupergraph {
            snapshot: configured.snapshot.clone(),
            runtime: configured.runtime.clone(),
        }
    }
}

type RouterSupergraphRuntimeCell = tokio::sync::OnceCell<Arc<RouterSupergraphRuntime>>;
type RouterSupergraphRuntimeCache = Mutex<VecDeque<(u64, Arc<RouterSupergraphRuntimeCell>)>>;

pub struct SchemaState {
    /// The supergraph configured through the router config that can be loaded (and polled)
    ///   - `Some` when the router's configured supergraph is available and has been loaded
    ///   - sometimes `None` when the supergraph is being fetched and built
    ///   - always `None` when the router is configured with `supergraph.source: plugin`
    configured: Arc<ArcSwap<Option<ConfiguredSupergraph>>>,
    // the cache of `RouterSupergraphRuntime`s for selected supergraphs, bounded by FIFO eviction
    runtime_cache: Arc<RouterSupergraphRuntimeCache>,
    runtime_cache_max_size: usize,
    // sender half for `RuntimeCacheCleanupTask` - registers a cache entry's retirement token so
    // the cleanup task removes it from the cache once its owner retires, and notifies it of FIFO
    // evictions so it can drop the now-pointless waiter instead of leaving it dormant. `None`
    // when the runtime cache cleanup task hasn't been registered (e.g. in tests constructing
    // `SchemaState` directly).
    runtime_cache_cleanup: Option<mpsc::UnboundedSender<RuntimeCacheCleanupMessage>>,
    pub telemetry_context: Arc<TelemetryContext>,
    pub callback_subscriptions: CallbackSubscriptionsMap,
    runtime_context: Arc<RouterSupergraphRuntimeContext>,
}

#[derive(Debug, thiserror::Error)]
pub enum SupergraphManagerError {
    #[error("Failed to load supergraph: {0}")]
    LoadSupergraphError(#[from] LoadSupergraphError),

    #[error(transparent)]
    SupergraphDataBuildError(#[from] SupergraphBuildError),
    #[error(transparent)]
    RouterSupergraphRuntimeError(#[from] RouterSupergraphRuntimeError),

    #[error("Unexpected: failed to load initial supergraph")]
    FailedToLoadInitialSupergraph,

    #[error("Error from plugin: {0}")]
    PluginError(String),

    #[error("Invalid supergraph configuration: {0}")]
    Configuration(String),
}

fn callback_runtime_config(
    config: &HiveRouterConfig,
) -> Result<Option<HttpCallbackRuntimeConfig>, SupergraphManagerError> {
    let Some(callback) = config.subscriptions.callback.as_ref() else {
        return Ok(None);
    };
    let raw = resolve_value_or_expression(&callback.public_url, "subscription callback public URL")
        .map_err(|error| SupergraphManagerError::Configuration(error.to_string()))?;
    let public_url = raw.parse::<Uri>().map_err(|error| {
        SupergraphManagerError::Configuration(format!(
            "invalid callback public URL '{raw}': {error}"
        ))
    })?;
    if public_url.scheme().is_none() || public_url.authority().is_none() {
        return Err(SupergraphManagerError::Configuration(format!(
            "callback public URL must be absolute: '{raw}'"
        )));
    }
    Ok(Some(HttpCallbackRuntimeConfig {
        public_url,
        heartbeat_interval: callback.heartbeat_interval,
    }))
}

impl ConfiguredSupergraph {
    async fn build(
        new_sdl: String,
        current: &ArcSwap<Option<ConfiguredSupergraph>>,
        router_config: &'static HiveRouterConfig,
        plugins: Option<&Arc<Vec<RouterPluginBoxed>>>,
        runtime_context: &RouterSupergraphRuntimeContext,
    ) -> Result<Self, SupergraphManagerError> {
        let mut new_ast = safe_parse_schema(&new_sdl).map_err(SupergraphBuildError::from)?;
        let mut on_end_callbacks = vec![];
        let mut new_supergraph = None;

        if let Some(plugins) = plugins {
            let current_supergraph_data = current
                .load()
                .as_ref()
                .as_ref()
                .map(SelectedSupergraph::from)
                .map(|selected| selected.snapshot);
            let mut start_payload = OnSupergraphLoadStartHookPayload {
                current_supergraph_data,
                new_ast,
            };
            for plugin in plugins.as_ref() {
                let result = plugin.on_supergraph_reload(start_payload);
                start_payload = result.payload;
                match result.control_flow {
                    StartControlFlow::Proceed => {}
                    StartControlFlow::EndWithResponse(plugin_res) => {
                        new_supergraph = Some(
                            plugin_res
                                .map_err(|err| SupergraphManagerError::PluginError(err.message)),
                        );
                        break;
                    }
                    StartControlFlow::OnEnd(callback) => on_end_callbacks.push(callback),
                }
            }
            new_ast = start_payload.new_ast;
        }

        let options = SupergraphOptions::try_from(router_config)
            .map_err(|error| SupergraphManagerError::Configuration(error.to_string()))?;
        let mut new_supergraph = new_supergraph.unwrap_or_else(|| {
            Supergraph::from_document(DEFAULT_SUPERGRAPH_NAME, new_ast, options)
                .map_err(SupergraphManagerError::from)
        })?;

        if !on_end_callbacks.is_empty() {
            let mut end_payload = OnSupergraphLoadEndHookPayload { new_supergraph };
            for callback in on_end_callbacks {
                let result = callback(end_payload);
                end_payload = result.payload;
                match result.control_flow {
                    EndControlFlow::Proceed => {}
                    EndControlFlow::EndWithResponse(plugin_res) => match plugin_res {
                        Ok(data) => end_payload.new_supergraph = data,
                        Err(err) => return Err(SupergraphManagerError::PluginError(err.message)),
                    },
                }
            }
            new_supergraph = end_payload.new_supergraph;
        }

        let snapshot = new_supergraph.snapshot();
        let runtime = RouterSupergraphRuntime::build(&snapshot, runtime_context).await?;
        Ok(Self {
            _owner: Arc::new(new_supergraph),
            snapshot,
            runtime: Arc::new(runtime),
        })
    }
}

impl SchemaState {
    /// Resolves the supergraph for a request, preferring a plugin-selected supergraph if present,
    /// falling back to the router's configured default if not. Returns `None` if neither is present.
    pub async fn select_supergraph(
        &self,
        req: &HttpRequest,
    ) -> Result<Option<SelectedSupergraph>, RouterSupergraphRuntimeError> {
        // already selected for this request (by a plugin or by the router's configured default)
        let already_selected = req.extensions().get::<SelectedSupergraph>().cloned();
        if let Some(already_selected) = already_selected {
            return Ok(Some(already_selected));
        }

        // not selected yet, maybe a plugin selected one for this request - this must be checked
        // before the configured default, otherwise a plugin's override could never take effect
        let plugin_supergraph = req.extensions().get::<SupergraphSnapshot>().cloned();
        let selected = self.select_supergraph_for(plugin_supergraph).await?;
        if let Some(selected) = &selected {
            req.extensions_mut().insert(selected.clone());
        }

        Ok(selected)
    }

    /// Selects the supergraph for an operation: `snapshot` when a plugin chose one, otherwise
    /// the router's configured default.
    pub(crate) async fn select_supergraph_for(
        &self,
        snapshot: Option<SupergraphSnapshot>,
    ) -> Result<Option<SelectedSupergraph>, RouterSupergraphRuntimeError> {
        if let Some(plugin_supergraph) = snapshot {
            // a plugin selected a supergraph for this request, maybe we cached its runtime (fast)
            // and if we didnt cache the runtime, we will build a new one (slow)

            let runtime = self.resolve_runtime(&plugin_supergraph).await?;

            let selected = SelectedSupergraph {
                snapshot: plugin_supergraph,
                runtime,
            };

            debug!(
                target: targets::SUPERGRAPH,
                name = %selected.snapshot.name,
                internal_id = selected.snapshot.cache_id,
                "supergraph was set from a plugin"
            );

            selected.record_selection();

            return Ok(Some(selected));
        }

        // no plugin-selected supergraph, fall back to the router's configured default
        let selected = self
            .configured
            .load()
            .as_ref()
            .as_ref()
            .map(SelectedSupergraph::from);

        if let Some(selected) = &selected {
            debug!(target: targets::SUPERGRAPH, "using supergraph from the configured default");

            selected.record_selection();
        }

        Ok(selected)
    }

    /// Returns the router's currently configured default runtime, if any (`None` for
    /// `supergraph.source: plugin`, or before the first supergraph has loaded).
    pub fn configured_runtime(&self) -> Option<Arc<RouterSupergraphRuntime>> {
        self.configured
            .load()
            .as_ref()
            .as_ref()
            .map(|configured| configured.runtime.clone())
    }

    /// Calls `f` for every runtime currently alive: every plugin-selected runtime still sitting
    /// in the bounded FIFO cache, plus the configured default (if any).
    pub fn for_each_runtime(&self, mut f: impl FnMut(&RouterSupergraphRuntime)) {
        if let Some(configured) = self.configured.load().as_ref() {
            f(&configured.runtime);
        }
        for (_, runtime) in self.runtime_cache.lock().unwrap().iter() {
            if let Some(runtime) = runtime.get() {
                f(runtime);
            }
        }
    }

    /// Resolves the runtime for a snapshot. The configured runtime is returned directly; plugin
    /// runtimes use the bounded FIFO cache, where cache hits do not refresh FIFO order.
    async fn resolve_runtime(
        &self,
        snapshot: &SupergraphSnapshot,
    ) -> Result<Arc<RouterSupergraphRuntime>, RouterSupergraphRuntimeError> {
        let cache_id = snapshot.cache_id;

        // skip all of the synchronisation mechanisms if the user is requesting the configured supergraph
        let configured_runtime = self
            .configured
            .load()
            .as_ref()
            .as_ref()
            .filter(|configured| configured.snapshot.cache_id == cache_id)
            .map(|configured| configured.runtime.clone());
        if let Some(runtime) = configured_runtime {
            return Ok(runtime);
        }

        if self.runtime_cache_max_size == 0 {
            return RouterSupergraphRuntime::build(snapshot, &self.runtime_context)
                .await
                .map(Arc::new);
        }

        let (cell, evicted, inserted) = {
            // its ok for the lock to expire in this scope - we only need to check for an existing
            // entry and insert a new one if missing. the runtime itself is built asynchronously
            // and cached in the `OnceCell` so that multiple requests racing to build the same runtime
            // only build it once without sync blocking the router by using a mutex
            let mut entries = self.runtime_cache.lock().unwrap();
            if let Some((_, runtime)) = entries.iter().find(|(id, _)| *id == cache_id) {
                (runtime.clone(), None, false)
            } else {
                let evicted = (entries.len() >= self.runtime_cache_max_size)
                    .then(|| entries.pop_front().map(|(id, _)| id))
                    .flatten();
                let cell = Arc::new(RouterSupergraphRuntimeCell::new());
                entries.push_back((cache_id, cell.clone()));
                (cell, evicted, true)
            }
        };

        if inserted {
            if let Some(sender) = &self.runtime_cache_cleanup {
                if let Some(evicted_id) = evicted {
                    sender
                        .send(RuntimeCacheCleanupMessage::Evicted(evicted_id))
                        .ok();
                }
                sender
                    .send(RuntimeCacheCleanupMessage::Registered(
                        cache_id,
                        snapshot.retirement_token(),
                    ))
                    .ok();
            }
        }

        match cell
            .get_or_try_init(|| async {
                RouterSupergraphRuntime::build(snapshot, &self.runtime_context)
                    .await
                    .map(Arc::new)
            })
            .await
        {
            Ok(runtime) => Ok(runtime.clone()),
            Err(error) => {
                self.runtime_cache
                    .lock()
                    .unwrap()
                    .retain(|(id, entry)| *id != cache_id || !Arc::ptr_eq(entry, &cell));
                Err(error)
            }
        }
    }

    /// Whether the configured default supergraph is loaded and current, which is what an
    /// operation no plugin selected a supergraph for runs against.
    pub(crate) fn has_configured_supergraph(&self) -> bool {
        self.configured
            .load()
            .as_ref()
            .as_ref()
            .is_some_and(|configured| !configured.snapshot.is_retired())
    }

    /// Returns true if the router is ready to serve requests, i.e. if a supergraph is available for
    /// the request (either plugin-selected or configured default).
    pub async fn is_ready(&self, req: &HttpRequest) -> bool {
        matches!(self.select_supergraph(req).await, Ok(Some(selected)) if !selected.snapshot.is_retired())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn new_from_config(
        bg_tasks_manager: &mut BackgroundTasksManager,
        telemetry_context: Arc<TelemetryContext>,
        router_config: &'static HiveRouterConfig,
        plugins: Option<Arc<Vec<RouterPluginBoxed>>>,
        event_providers: EventProviders,
        active_subscriptions: ActiveSubscriptions,
        storage_manager: Arc<StorageManager>,
        persisted_documents_background_tasks: PersistedDocumentsBackgroundTaskController,
        hive_usage_reporting_background_tasks: HiveUsageReportingBackgroundTaskController,
        in_process: bool,
    ) -> Result<Self, SupergraphManagerError> {
        let configured: Arc<ArcSwap<Option<ConfiguredSupergraph>>> =
            Arc::new(ArcSwap::from(Arc::new(None)));

        // single callback-subscriptions map for the router: the configured reload path and
        // every lazily built plugin runtime wire their subgraph executors to this same map, and
        // the heartbeat enforcer below watches it too. building a runtime with a *different* map
        // would silently break callback routing and heartbeat enforcement for it
        let callback_subscriptions: CallbackSubscriptionsMap = Arc::new(DashMap::new());
        let runtime_context = Arc::new(RouterSupergraphRuntimeContext {
            event_providers,
            telemetry: telemetry_context.clone(),
            cache: router_config.cache.supergraph.clone(),
            callback_subscriptions: callback_subscriptions.clone(),
            callback: callback_runtime_config(router_config)?,
            persisted_documents_background_tasks,
            hive_usage_reporting_background_tasks,
            hive: router_config.telemetry.hive.clone(),
            storage_manager: storage_manager.clone(),
            graphql_endpoint: router_config.http.graphql_endpoint.clone(),
            in_process,
        });

        // `supergraph.source: plugin` has no configured source at all... no loader, no polling
        // task, no configured-default value. a plugin must select a supergraph for every request
        // that needs one and the plugin author is responsible for maintaining the supergraphs
        if !matches!(router_config.supergraph, SupergraphSource::Plugin) {
            // validate configured storage before async schema loading so static config errors still fail startup
            let _ = PersistedDocumentsRuntime::resolve_storage_runtime(
                &router_config.persisted_documents,
                &storage_manager,
            )
            .map_err(RouterSupergraphRuntimeError::PersistedDocumentsError)?;

            let (tx, mut rx) = mpsc::channel::<String>(1);
            let background_loader = Arc::new(SupergraphBackgroundLoader::new(
                &router_config.supergraph,
                tx,
                telemetry_context.metrics.clone(),
                storage_manager.clone(),
            )?);

            bg_tasks_manager.register_task(SupergraphBackgroundLoaderTask(background_loader));

            let configured_spawn_clone = configured.clone();
            let task_telemetry = telemetry_context.clone();
            let runtime_context_for_reload = runtime_context.clone();

            bg_tasks_manager.register_handle(async move {
                let supergraph_metrics = &task_telemetry.metrics.supergraph;
                while let Some(new_sdl) = rx.recv().await {
                    let process_capture = supergraph_metrics.capture_process();
                    debug!("Received new supergraph SDL, building new supergraph state...");

                    match ConfiguredSupergraph::build(
                        new_sdl,
                        &configured_spawn_clone,
                        router_config,
                        plugins.as_ref(),
                        &runtime_context_for_reload,
                    )
                    .await
                    {
                        Ok(new_configured) => {
                            let (connectors, connector_sources) = new_configured
                                .snapshot
                                .planner
                                .connectors
                                .as_deref()
                                .map(|defs| {
                                    defs.graphs.values().fold((0, 0), |(c, s), graph| {
                                        (c + graph.connectors.len(), s + graph.sources.len())
                                    })
                                })
                                .unzip();
                            // swapping in the new value here is enough: the previous
                            // `ConfiguredSupergraph`'s owner `Arc<Supergraph>` is only kept alive
                            // by this slot (ordinary requests only ever hold a snapshot),
                            // so once it's replaced its `Drop` publishes retirement and every
                            // subscription producer selected from it terminates on its own -
                            // no global subscription closure needed here
                            configured_spawn_clone.store(Arc::new(Some(new_configured)));
                            info!(
                                target: targets::SUPERGRAPH,
                                connectors,
                                connector_sources,
                                "new supergraph activated"
                            );
                            process_capture.finish_ok();
                        }
                        Err(e) => {
                            process_capture.finish_error();
                            if configured_spawn_clone.load().is_some() {
                                error!(
                                    target: targets::SUPERGRAPH,
                                    error = %e,
                                    "supergraph failed to build, keeping the previous one"
                                );
                            } else {
                                error!(
                                    target: targets::SUPERGRAPH,
                                    error = %e,
                                    "supergraph failed to build"
                                );
                            }
                        }
                    }
                }
            });
        }

        // kick off subscriptions/subgraphs that are idling/timed out due to missed heartbeats
        if let Some(ref callback_config) = router_config.subscriptions.callback {
            if !callback_config.heartbeat_interval.is_zero() {
                let enforcer_subs = callback_subscriptions.clone();
                let heartbeat_interval = callback_config.heartbeat_interval;
                bg_tasks_manager.register_task(CallbackHeartbeatEnforcerTask {
                    callback_subscriptions: enforcer_subs,
                    heartbeat_interval,
                });
            }
        }

        // `active_subscriptions` is retained by the caller for the lifetime of the router; no
        // per-supergraph subscription index is needed here since each producer terminates
        // itself by observing its own selected supergraph's retirement token.
        let _ = active_subscriptions;

        let runtime_cache_max_size = router_config.cache.router.plugin_supergraph_runtimes;
        // we're not allocating with capacity because we want to let this grow
        // as needed so a large configured limit doesn't allocate up front
        let runtime_cache: Arc<RouterSupergraphRuntimeCache> =
            Arc::new(Mutex::new(VecDeque::new()));
        let (cleanup_tx, cleanup_rx) = mpsc::unbounded_channel();
        bg_tasks_manager.register_task(RuntimeCacheCleanupTask {
            runtime_cache: runtime_cache.clone(),
            registrations: tokio::sync::Mutex::new(cleanup_rx),
        });

        Ok(Self {
            configured,
            runtime_cache,
            runtime_cache_max_size,
            runtime_cache_cleanup: Some(cleanup_tx),
            telemetry_context: telemetry_context.clone(),
            callback_subscriptions,
            runtime_context,
        })
    }
}

pub struct SupergraphBackgroundLoader {
    loader: Box<dyn SupergraphLoader + Send + Sync>,
    sender: Arc<mpsc::Sender<String>>,
    metrics: Arc<Metrics>,
}

impl SupergraphBackgroundLoader {
    pub fn new(
        config: &SupergraphSource,
        sender: mpsc::Sender<String>,
        metrics: Arc<Metrics>,
        storage_manager: Arc<StorageManager>,
    ) -> Result<Self, LoadSupergraphError> {
        let loader = resolve_from_config(config, storage_manager)?;

        Ok(Self {
            loader,
            sender: Arc::new(sender),
            metrics,
        })
    }
}

pub struct SupergraphBackgroundLoaderTask(pub Arc<SupergraphBackgroundLoader>);

#[async_trait]
impl BackgroundTask for SupergraphBackgroundLoaderTask {
    fn id(&self) -> &str {
        "supergraph-background-loader"
    }

    async fn run(&self, token: CancellationToken) {
        let supergraph_metrics = &self.0.metrics.supergraph;
        // initial load happens here so startup probes remain available while the source is fetched
        loop {
            if token.is_cancelled() {
                trace!(target: targets::SUPERGRAPH, "background task cancelled");
                break;
            }

            let poll_capture = supergraph_metrics.capture_poll();
            match self.0.loader.load().await {
                Ok(ReloadSupergraphResult::Unchanged) => {
                    debug!(target: targets::SUPERGRAPH, "supergraph fetched successfully with no changes");
                    poll_capture.finish_not_modified();
                }
                Ok(ReloadSupergraphResult::Changed { new_sdl }) => {
                    info!(target: targets::SUPERGRAPH, "supergraph loaded successfully with changes, updating...");

                    if self.0.sender.clone().send(new_sdl).await.is_err() {
                        error!(target: targets::SUPERGRAPH, "failed to send new supergraph SDL: receiver dropped");
                        poll_capture.finish_error();

                        break;
                    }

                    poll_capture.finish_updated();
                }
                Err(err) => {
                    error!(target: targets::SUPERGRAPH, error = ?err, "failed to load supergraph");
                    poll_capture.finish_error();
                }
            }

            if let Some(interval) = self.0.loader.reload_interval() {
                debug!(target: targets::SUPERGRAPH, interval_ms = interval.as_millis(), "waiting before checking again for supergraph changes");
                tokio::select! {
                    _ = token.cancelled() => {
                        trace!(target: targets::SUPERGRAPH, "background task cancelled");
                        break;
                    }
                    _ = tokio::time::sleep(interval) => {}
                }
            } else {
                debug!(target: targets::SUPERGRAPH, "poll interval not configured for supergraph changes, skipping");
                break;
            }
        }
    }
}

/// Message sent to `RuntimeCacheCleanupTask` over its registration channel.
enum RuntimeCacheCleanupMessage {
    /// A new cache entry was inserted - watch its retirement token so the entry can be removed
    /// promptly once its owner retires, instead of waiting for FIFO eviction.
    Registered(u64, CancellationToken),
    /// A cache entry was pushed out by bounded FIFO eviction - if a waiter was registered for
    /// it, drop it. Otherwise it would keep watching a retirement token for an entry that's
    /// already gone from the cache, sitting dormant until (if ever) the owner retires.
    Evicted(u64),
}

/// Router-managed background task that removes runtime-cache entries once their owner retires,
/// instead of waiting for bounded FIFO eviction to eventually push them out.
///
/// Runtimes are registered dynamically (one registration per cache insertion, after router
/// initialization), so this is a single long-lived task fed through `registrations` rather than
/// an unmanaged spawned task per runtime. Registration is deduplicated by cache id: a FIFO
/// eviction followed by reinsertion of the same still-live owner must not create a second waiter
/// for it.
///
/// This does not make the runtime cache itself reject retired entries - it only ever removes
/// them eventually. Requests already holding a cloned `Arc<RouterSupergraphRuntime>` are
/// unaffected by the removal; see the retirement checks in `pipeline/mod.rs` and
/// `pipeline/websocket_server.rs` that still gate on retirement directly.
struct RuntimeCacheCleanupTask {
    runtime_cache: Arc<RouterSupergraphRuntimeCache>,
    registrations: tokio::sync::Mutex<mpsc::UnboundedReceiver<RuntimeCacheCleanupMessage>>,
}

#[async_trait]
impl BackgroundTask for RuntimeCacheCleanupTask {
    fn id(&self) -> &str {
        "runtime-cache-cleanup"
    }

    async fn run(&self, token: CancellationToken) {
        let mut registrations = self.registrations.lock().await;

        // per-waiter cancellation, so an evicted entry's waiter can be dropped without waiting
        // for its retirement token (which may never fire, or fire long after eviction)
        let mut waiter_cancels: HashMap<u64, CancellationToken> = HashMap::new();
        let mut waiters = FuturesUnordered::new();

        loop {
            tokio::select! {
                _ = token.cancelled() => {
                    debug!("runtime cache cleanup task cancelled, stopping");
                    return;
                }
                registered = registrations.recv() => {
                    match registered {
                        None => {
                            debug!("runtime cache cleanup registration channel closed, stopping");
                            return;
                        }
                        Some(RuntimeCacheCleanupMessage::Registered(cache_id, retirement)) => {
                            // dedup by cache id: FIFO eviction + reinsertion of the same live
                            // owner must not create a second waiter for it
                            if let hash_map::Entry::Vacant(entry) =
                                waiter_cancels.entry(cache_id)
                            {
                                let waiter_cancel = CancellationToken::new();
                                entry.insert(waiter_cancel.clone());
                                waiters.push(async move {
                                    tokio::select! {
                                        _ = retirement.cancelled() => Some(cache_id),
                                        _ = waiter_cancel.cancelled() => None,
                                    }
                                });
                            }
                        }
                        Some(RuntimeCacheCleanupMessage::Evicted(cache_id)) => {
                            // cancel the waiter for this id (if any) - it would otherwise sit
                            // dormant, watching a retirement token for an entry that's already
                            // gone from the cache
                            if let Some(waiter_cancel) = waiter_cancels.remove(&cache_id) {
                                waiter_cancel.cancel();
                            }
                        }
                    }
                }
                Some(resolved) = waiters.next(), if !waiters.is_empty() => {
                    let Some(cache_id) = resolved else {
                        // waiter was cancelled due to eviction, already removed from
                        // `waiter_cancels` at cancellation time
                        continue;
                    };
                    waiter_cancels.remove(&cache_id);
                    let mut entries = self.runtime_cache.lock().unwrap();
                    // no-op if already gone (FIFO eviction raced us, or already removed) -
                    // removing the entry only drops the cache's Arc, active requests and
                    // streams hold their own clone and keep running through it
                    entries.retain(|(id, _)| *id != cache_id);
                }
            }
        }
    }
}

struct CallbackHeartbeatEnforcerTask {
    callback_subscriptions: CallbackSubscriptionsMap,
    heartbeat_interval: Duration,
}

#[async_trait]
impl BackgroundTask for CallbackHeartbeatEnforcerTask {
    fn id(&self) -> &str {
        "http-callback-heartbeat-enforcer"
    }

    async fn run(&self, token: CancellationToken) {
        use std::time::Instant;

        loop {
            tokio::select! {
                _ = token.cancelled() => {
                    debug!(target: targets::HTTP_CALLBACK, "heartbeat enforcer cancelled, stopping");
                    return;
                }
                _ = tokio::time::sleep(self.heartbeat_interval) => {}
            }

            let mut timed_out = Vec::new();
            for entry in self.callback_subscriptions.iter() {
                let last = *entry.value().last_heartbeat.lock().unwrap();
                // heartbeat interval and some grace period to account for potential network delays
                #[cfg(not(feature = "testing"))]
                let grace_period = std::time::Duration::from_millis(1000);
                // when dealing with tests that run in parallel in the CI, we need to increase the
                // grace period to avoid flaky tests due to timing issues with runner under pressure
                #[cfg(feature = "testing")]
                let grace_period = std::time::Duration::from_millis(2000);
                let deadline = self.heartbeat_interval + grace_period;
                let elapsed = match last {
                    // first check hasn't arrived yet, measure from creation time instead
                    None => Instant::now().duration_since(entry.value().created_at),
                    Some(last) => Instant::now().duration_since(last),
                };
                if elapsed > deadline {
                    timed_out.push(entry.key().clone());
                }
            }

            // separate iter so that we dont mess up the slice while looping
            for id in timed_out {
                debug!(
                    target: targets::HTTP_CALLBACK,
                    subscription_id = %id,
                    "terminating subscription due to http callback subgraph missed heartbeat"
                );

                if let Some((_, sub)) = self.callback_subscriptions.remove(&id) {
                    // don't wait for a slow client while other subscriptions need heartbeat checks
                    sub.sender.finish(CallbackMessage::Complete(Some(
                        CallbackFailure::HeartbeatTimeout,
                    )));
                }
            }
        }
    }
}

#[cfg(test)]
mod plugin_runtime_cache_tests {
    use super::*;
    use crate::config::cache::CacheLimitsConfig;

    const TEST_SUPERGRAPH_SDL: &str =
        include_str!("../../../plugin_examples/replace_schema/supergraph.graphql");

    fn test_schema_state() -> SchemaState {
        let telemetry_context = Arc::new(TelemetryContext::from_propagation_config(
            &Default::default(),
            &Default::default(),
        ));
        let callback_subscriptions = Arc::new(DashMap::new());
        let (persisted_documents_background_tasks, _) =
            crate::pipeline::persisted_documents::PersistedDocumentsBackgroundTasks::new();
        let (hive_usage_reporting_background_tasks, _) =
            crate::pipeline::usage_reporting::HiveUsageReportingBackgroundTasks::new();
        let runtime_context = Arc::new(RouterSupergraphRuntimeContext {
            event_providers: Default::default(),
            telemetry: telemetry_context.clone(),
            cache: Default::default(),
            callback_subscriptions: callback_subscriptions.clone(),
            callback: None,
            persisted_documents_background_tasks,
            hive_usage_reporting_background_tasks,
            hive: None,
            storage_manager: Arc::new(StorageManager::new(&Default::default()).unwrap()),
            graphql_endpoint: "/graphql".to_string(),
            in_process: false,
        });
        SchemaState {
            configured: Arc::new(ArcSwap::from(Arc::new(None))),
            runtime_cache: Arc::new(Mutex::new(VecDeque::new())),
            runtime_cache_max_size: crate::config::cache::RouterCacheConfig::default()
                .plugin_supergraph_runtimes,
            runtime_cache_cleanup: None,
            telemetry_context,
            callback_subscriptions,
            runtime_context,
        }
    }

    /// Same as [`test_schema_state`], but with Hive usage reporting enabled so
    /// `RouterSupergraphRuntime` actually builds a live `hive_usage_agent`.
    ///
    /// Related: https://github.com/graphql-hive/router/issues/1439
    fn test_schema_state_with_hive_usage_reporting() -> SchemaState {
        let mut state = test_schema_state();
        state.runtime_context = Arc::new(RouterSupergraphRuntimeContext {
            event_providers: state.runtime_context.event_providers.clone(),
            telemetry: state.runtime_context.telemetry.clone(),
            cache: Default::default(),
            callback_subscriptions: state.runtime_context.callback_subscriptions.clone(),
            callback: state.runtime_context.callback.clone(),
            persisted_documents_background_tasks: state
                .runtime_context
                .persisted_documents_background_tasks
                .clone(),
            hive_usage_reporting_background_tasks: state
                .runtime_context
                .hive_usage_reporting_background_tasks
                .clone(),
            hive: Some(HiveTelemetryConfig {
                token: Some(
                    crate::config::primitives::value_or_expression::ValueOrExpression::Value(
                        "token".to_string(),
                    ),
                ),
                usage_reporting: crate::config::usage_reporting::UsageReportingConfig {
                    enabled: true,
                    ..Default::default()
                },
                ..Default::default()
            }),
            storage_manager: state.runtime_context.storage_manager.clone(),
            graphql_endpoint: state.runtime_context.graphql_endpoint.clone(),
            in_process: false,
        });
        state
    }

    fn test_owner() -> Arc<Supergraph> {
        crate::init_rustls_crypto_provider();
        Arc::new(
            Supergraph::from_sdl("test", TEST_SUPERGRAPH_SDL, SupergraphOptions::default())
                .expect("valid test supergraph SDL"),
        )
    }

    /// Same as [`test_schema_state`], but with the cache limits a router config would supply.
    fn test_schema_state_with_cache(cache: SupergraphCacheConfig) -> SchemaState {
        // `Supergraph::from_sdl` needs the process-level provider; install it here (idempotent)
        // so tests using this helper pass in isolation instead of relying on another test
        // having installed it first in the same process.
        crate::init_rustls_crypto_provider();
        let mut state = test_schema_state();
        let context = state.runtime_context.clone();
        state.runtime_context = Arc::new(RouterSupergraphRuntimeContext {
            event_providers: context.event_providers.clone(),
            telemetry: context.telemetry.clone(),
            cache,
            callback_subscriptions: context.callback_subscriptions.clone(),
            callback: context.callback.clone(),
            persisted_documents_background_tasks: context
                .persisted_documents_background_tasks
                .clone(),
            hive_usage_reporting_background_tasks: context
                .hive_usage_reporting_background_tasks
                .clone(),
            hive: context.hive.clone(),
            storage_manager: context.storage_manager.clone(),
            graphql_endpoint: context.graphql_endpoint.clone(),
            in_process: false,
        });
        state
    }

    #[ntex::test]
    async fn supergraph_caches_inherit_the_config_unless_the_variant_overrides_them() {
        let state = test_schema_state_with_cache(SupergraphCacheConfig {
            validation: CacheLimitsConfig::default().with_max_entries(7),
            normalization: CacheLimitsConfig::default().with_max_entries(8),
            query_plans: CacheLimitsConfig::default()
                .with_max_entries(9)
                .with_time_to_live(Some(Duration::from_secs(1800)))
                .with_time_to_idle(Some(Duration::from_secs(300))),
        });

        // a variant that sets nothing gets every configured limit
        let inheriting = test_owner();
        let runtime =
            RouterSupergraphRuntime::build(&inheriting.snapshot(), &state.runtime_context)
                .await
                .unwrap();
        assert_eq!(runtime.validate_cache.policy().max_capacity(), Some(7));
        assert_eq!(runtime.normalize_cache.policy().max_capacity(), Some(8));
        assert_eq!(runtime.plan_cache.policy().max_capacity(), Some(9));
        assert_eq!(
            runtime.plan_cache.policy().time_to_live(),
            Some(Duration::from_secs(1800))
        );
        assert_eq!(
            runtime.plan_cache.policy().time_to_idle(),
            Some(Duration::from_secs(300))
        );
        // caches without configured expiry stay expiry-free
        assert_eq!(runtime.validate_cache.policy().time_to_live(), None);
        assert_eq!(runtime.validate_cache.policy().time_to_idle(), None);

        // overriding one cache leaves the others inheriting
        let mut options = SupergraphOptions::default();
        options.cache.query_plans.set_max_entries(3);
        let overriding = Supergraph::from_sdl("test", TEST_SUPERGRAPH_SDL, options)
            .expect("valid test supergraph SDL");
        let runtime =
            RouterSupergraphRuntime::build(&overriding.snapshot(), &state.runtime_context)
                .await
                .unwrap();
        assert_eq!(runtime.plan_cache.policy().max_capacity(), Some(3));
        // untouched dimensions of an overridden cache still inherit the config
        assert_eq!(
            runtime.plan_cache.policy().time_to_live(),
            Some(Duration::from_secs(1800))
        );
        assert_eq!(
            runtime.plan_cache.policy().time_to_idle(),
            Some(Duration::from_secs(300))
        );
        assert_eq!(runtime.validate_cache.policy().max_capacity(), Some(7));
        assert_eq!(runtime.normalize_cache.policy().max_capacity(), Some(8));
    }

    #[ntex::test]
    async fn supergraph_cache_overrides_can_chain_expiry_dimensions() {
        let state = test_schema_state_with_cache(SupergraphCacheConfig {
            validation: CacheLimitsConfig::default().with_max_entries(7),
            normalization: CacheLimitsConfig::default().with_max_entries(8),
            query_plans: CacheLimitsConfig::default()
                .with_max_entries(9)
                .with_time_to_live(Some(Duration::from_secs(1800)))
                .with_time_to_idle(Some(Duration::from_secs(300))),
        });

        // chained setters must preserve every dimension instead of resetting the others
        let mut options = SupergraphOptions::default();
        options
            .cache
            .query_plans
            .set_max_entries(3)
            .set_time_to_live(Some(Duration::from_secs(60)))
            .set_time_to_idle(Some(Duration::from_secs(10)));
        let overriding = Supergraph::from_sdl("test", TEST_SUPERGRAPH_SDL, options)
            .expect("valid test supergraph SDL");
        let runtime =
            RouterSupergraphRuntime::build(&overriding.snapshot(), &state.runtime_context)
                .await
                .unwrap();
        assert_eq!(runtime.plan_cache.policy().max_capacity(), Some(3));
        assert_eq!(
            runtime.plan_cache.policy().time_to_live(),
            Some(Duration::from_secs(60))
        );
        assert_eq!(
            runtime.plan_cache.policy().time_to_idle(),
            Some(Duration::from_secs(10))
        );
        // untouched caches still inherit the config
        assert_eq!(runtime.validate_cache.policy().max_capacity(), Some(7));
        assert_eq!(runtime.validate_cache.policy().time_to_live(), None);

        // passing None disables an expiry the config sets, without touching other dimensions
        let mut options = SupergraphOptions::default();
        options
            .cache
            .query_plans
            .set_time_to_live(None)
            .set_time_to_idle(None);
        let overriding = Supergraph::from_sdl("test", TEST_SUPERGRAPH_SDL, options)
            .expect("valid test supergraph SDL");
        let runtime =
            RouterSupergraphRuntime::build(&overriding.snapshot(), &state.runtime_context)
                .await
                .unwrap();
        assert_eq!(runtime.plan_cache.policy().time_to_live(), None);
        assert_eq!(runtime.plan_cache.policy().time_to_idle(), None);
        assert_eq!(runtime.plan_cache.policy().max_capacity(), Some(9));
    }

    #[ntex::test]
    async fn events_require_a_configured_provider_before_activation() {
        crate::init_rustls_crypto_provider();
        let state = test_schema_state();
        let owner = Supergraph::from_sdl(
            "test",
            include_str!("query_planner/tests/fixtures/events/supergraph.graphql"),
            SupergraphOptions::default(),
        )
        .unwrap();
        assert!(matches!(
            RouterSupergraphRuntime::build(&owner.snapshot(), &state.runtime_context).await,
            Err(RouterSupergraphRuntimeError::ConnectorInitError(error))
                if error.to_string() == "Unknown event provider 'bus' for subgraph 'events'"
        ));
    }

    mod event_providers {
        use super::*;
        use crate::{
            config::{subscriptions::EventProviderConfig, PluginConfig},
            executor::{
                executors::event_provider::{
                    EventMessage, EventProvider, EventProviderError, EventSubscription,
                },
                hooks::on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
                plugin_trait::RouterPlugin,
            },
            PluginRegistry,
        };
        use futures::stream::BoxStream;
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Weak,
        };

        struct TestPlugin;

        static TASK_STARTED: AtomicBool = AtomicBool::new(false);
        static PROVIDER: Mutex<Weak<TestPlugin>> = Mutex::new(Weak::new());

        struct ProviderTask {
            _provider: Arc<TestPlugin>,
        }

        #[async_trait]
        impl BackgroundTask for ProviderTask {
            fn id(&self) -> &str {
                "provider"
            }

            async fn run(&self, token: CancellationToken) {
                TASK_STARTED.store(true, Ordering::SeqCst);
                token.cancelled().await;
            }
        }

        #[async_trait]
        impl EventProvider for TestPlugin {
            async fn subscribe(
                &self,
                _: &EventSubscription<'_>,
            ) -> Result<
                BoxStream<'static, Result<EventMessage, EventProviderError>>,
                EventProviderError,
            > {
                unreachable!()
            }
        }

        impl RouterPlugin for TestPlugin {
            type Config = String;

            fn plugin_name() -> &'static str {
                "test"
            }

            fn on_plugin_init(mut payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
                let mode = payload.config()?;
                assert_eq!(payload.event_provider_names().collect::<Vec<_>>(), ["bus"]);
                if mode != "skip" {
                    let provider = Arc::new(Self);
                    if matches!(mode.as_str(), "disable" | "error") {
                        *PROVIDER.lock().unwrap() = Arc::downgrade(&provider);
                        payload.register_background_task(ProviderTask {
                            _provider: provider.clone(),
                        });
                    }
                    payload.register_event_provider("bus", provider)?;
                }
                match mode.as_str() {
                    "disable" => return payload.disable_plugin(),
                    "error" => return Err("failed".into()),
                    "duplicate" => payload.register_event_provider("bus", Arc::new(Self))?,
                    "unbound" => payload.register_event_provider("other", Arc::new(Self))?,
                    _ => {}
                }
                payload.initialize_plugin(Self)
            }
        }

        async fn start(
            mode: &str,
        ) -> Result<(&'static HiveRouterConfig, Arc<SchemaState>), crate::error::RouterInitError>
        {
            crate::init_rustls_crypto_provider();
            let mut config = HiveRouterConfig::default();
            config.supergraph = SupergraphSource::Plugin;
            config.event_providers.insert(
                "bus".into(),
                EventProviderConfig::Plugin {
                    plugin: "test".into(),
                },
            );
            if mode != "missing" {
                config.plugins.insert(
                    "test".into(),
                    PluginConfig {
                        enabled: mode != "disabled",
                        warn_on_error: mode == "error",
                        config: mode.into(),
                    },
                );
            }
            let config = config.into_static();
            let (_, state) = crate::configure_app_from_config(
                config,
                TelemetryContext::from_propagation_config(&Default::default(), &Default::default()),
                &mut BackgroundTasksManager::new(),
                PluginRegistry::new().register::<TestPlugin>(),
            )
            .await?;
            Ok((config, state))
        }

        #[ntex::test]
        async fn rejects_missing_or_disabled_plugins() {
            for mode in ["missing", "disabled"] {
                let error = start(mode).await.err().unwrap();
                assert_eq!(
                    error.to_string(),
                    "Event provider 'bus' requires plugin 'test' to be configured and enabled"
                );
            }
        }

        #[ntex::test]
        async fn requires_registration_from_enabled_plugins() {
            let error = start("skip").await.err().unwrap();
            assert_eq!(
                error.to_string(),
                "Plugin 'test' did not register event provider 'bus'"
            );
        }

        #[ntex::test]
        async fn discards_providers_and_tasks_when_plugins_disable_themselves_or_fail() {
            for mode in ["disable", "error"] {
                let error = start(mode).await.err().unwrap();
                assert_eq!(
                    error.to_string(),
                    "Plugin 'test' did not register event provider 'bus'"
                );
                assert!(PROVIDER.lock().unwrap().upgrade().is_none());
                assert!(!TASK_STARTED.load(Ordering::SeqCst));
            }
        }

        #[ntex::test]
        async fn rejects_duplicate_and_unbound_registrations() {
            for (mode, reason) in [
                ("duplicate", "Event provider 'bus' is already registered"),
                (
                    "unbound",
                    "Event provider 'other' is not bound to plugin 'test'",
                ),
            ] {
                let error = start(mode).await.err().unwrap();
                assert_eq!(
                    error.to_string(),
                    format!("Failed to initialize the plugin 'test': {reason}")
                );
            }
        }

        #[ntex::test]
        async fn reuses_the_registered_provider_across_reloads_and_plugin_selections() {
            let (config, state) = start("register").await.unwrap();
            let sdl = include_str!("query_planner/tests/fixtures/events/supergraph.graphql");
            let provider = &state.runtime_context.event_providers["bus"];
            for schema in [sdl.to_owned(), sdl.replace("updates(", "changes(")] {
                let next = ConfiguredSupergraph::build(
                    schema,
                    &state.configured,
                    config,
                    None,
                    &state.runtime_context,
                )
                .await
                .unwrap();
                assert!(Arc::ptr_eq(
                    provider,
                    next.runtime
                        .subgraph_executor_map
                        .event_provider("events", "quote")
                ));
                state.configured.store(Arc::new(Some(next)));
            }
            let selected =
                Supergraph::from_sdl("variant", sdl, SupergraphOptions::default()).unwrap();
            let runtime = state.resolve_runtime(&selected.snapshot()).await.unwrap();
            assert!(Arc::ptr_eq(
                provider,
                runtime
                    .subgraph_executor_map
                    .event_provider("events", "quote")
            ));
        }
    }

    #[ntex::test]
    async fn graph_bound_options_stay_isolated_between_live_owners() {
        crate::init_rustls_crypto_provider();
        let state = test_schema_state();
        let mut first_options = SupergraphOptions::default();
        first_options.hive_target = Some("example/router/first".to_string());
        first_options.error_masking.redacted_error_message = "first".to_string();
        let mut second_options = SupergraphOptions::default();
        second_options.hive_target = Some("example/router/second".to_string());
        second_options.error_masking.redacted_error_message = "second".to_string();
        second_options.traffic_shaping.all.forward_operation_name = true;

        let first =
            Arc::new(Supergraph::from_sdl("first", TEST_SUPERGRAPH_SDL, first_options).unwrap());
        let second =
            Arc::new(Supergraph::from_sdl("second", TEST_SUPERGRAPH_SDL, second_options).unwrap());
        let first_runtime = state.resolve_runtime(&first.snapshot()).await.unwrap();
        let second_runtime = state.resolve_runtime(&second.snapshot()).await.unwrap();

        assert_eq!(
            first.options.hive_target.as_deref(),
            Some("example/router/first")
        );
        assert_eq!(
            second.options.hive_target.as_deref(),
            Some("example/router/second")
        );
        assert_eq!(first.options.error_masking.redacted_error_message, "first");
        assert_eq!(
            second.options.error_masking.redacted_error_message,
            "second"
        );
        assert!(!first_runtime
            .operation_name_forward_config
            .should_forward("products"));
        assert!(second_runtime
            .operation_name_forward_config
            .should_forward("products"));
        assert!(!Arc::ptr_eq(&first_runtime, &second_runtime));
    }

    #[ntex::test]
    async fn supergraph_lifetime_is_cancelled_only_after_the_final_runtime_reference_drops() {
        let state = test_schema_state();
        let owner = test_owner();
        let runtime = Arc::new(
            RouterSupergraphRuntime::build(&owner.snapshot(), &state.runtime_context)
                .await
                .unwrap(),
        );
        let lifetime = runtime.supergraph_lifetime.clone();
        let retained_runtime = runtime.clone();

        drop(runtime);
        tokio::task::yield_now().await;
        assert!(!lifetime.is_cancelled());

        drop(retained_runtime);
        tokio::time::timeout(Duration::from_secs(1), lifetime.cancelled())
            .await
            .expect("final runtime drop should cancel its background workers promptly");
    }

    // Regression test for https://github.com/graphql-hive/router/issues/1439: retiring a
    // supergraph generation with Hive usage reporting enabled dropped the runtime's
    // `hive_usage_agent`, which used to abort the process on ntex's current-thread runtime.
    #[ntex::test]
    async fn dropping_a_runtime_with_hive_usage_reporting_does_not_panic() {
        let state = test_schema_state_with_hive_usage_reporting();
        let owner = test_owner();
        let runtime = RouterSupergraphRuntime::build(&owner.snapshot(), &state.runtime_context)
            .await
            .unwrap();

        assert!(runtime.hive_usage_agent.is_some());

        drop(runtime);
    }

    #[ntex::test]
    async fn reusing_same_supergraph_reuses_one_runtime() {
        let state = test_schema_state();
        let owner = test_owner();
        let snapshot = owner.snapshot();

        let first = state.resolve_runtime(&snapshot).await.unwrap();
        let second = state.resolve_runtime(&snapshot).await.unwrap();

        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(state.runtime_cache.lock().unwrap().len(), 1);
    }

    #[ntex::test]
    async fn concurrent_resolves_build_one_runtime() {
        let state = Arc::new(test_schema_state());
        let owner = test_owner();
        let snapshot = owner.snapshot();
        let runtimes = futures::future::join_all((0..8).map(|_| {
            let state = state.clone();
            let snapshot = snapshot.clone();
            async move { state.resolve_runtime(&snapshot).await.unwrap() }
        }))
        .await;

        // the first thread builds while holding the mutex, then every other thread observes
        // its cache entry instead of building and inserting another runtime
        assert!(runtimes[1..]
            .iter()
            .all(|runtime| Arc::ptr_eq(&runtimes[0], runtime)));
        assert_eq!(state.runtime_cache.lock().unwrap().len(), 1);
    }

    #[ntex::test]
    async fn distinct_supergraph_instances_get_distinct_runtimes() {
        let state = test_schema_state();

        let a = test_owner();
        let b = test_owner();
        // distinct cache ids even though the content is identical.
        assert_ne!(a.cache_id, b.cache_id);

        let runtime_a = state.resolve_runtime(&a.snapshot()).await.unwrap();
        let runtime_b = state.resolve_runtime(&b.snapshot()).await.unwrap();

        assert!(!Arc::ptr_eq(&runtime_a, &runtime_b));
        assert_eq!(state.runtime_cache.lock().unwrap().len(), 2);
    }

    #[ntex::test]
    async fn configured_selection_stays_pinned_to_the_request_after_rotation() {
        let state = test_schema_state();
        let first_owner = test_owner();
        let first_snapshot = first_owner.snapshot();
        let first_id = first_snapshot.cache_id;
        let first_runtime = Arc::new(
            RouterSupergraphRuntime::build(&first_snapshot, &state.runtime_context)
                .await
                .unwrap(),
        );
        state.configured.store(Arc::new(Some(ConfiguredSupergraph {
            _owner: first_owner,
            snapshot: first_snapshot.clone(),
            runtime: first_runtime.clone(),
        })));

        let resolved_runtime = state.resolve_runtime(&first_snapshot).await.unwrap();
        assert!(Arc::ptr_eq(&resolved_runtime, &first_runtime));
        assert!(state.runtime_cache.lock().unwrap().is_empty());

        let req = ntex::web::test::TestRequest::default().to_http_request();
        assert_eq!(
            state
                .select_supergraph(&req)
                .await
                .unwrap()
                .unwrap()
                .snapshot
                .cache_id,
            first_id
        );

        let second_owner = test_owner();
        let second_snapshot = second_owner.snapshot();
        let second_runtime = Arc::new(
            RouterSupergraphRuntime::build(&second_snapshot, &state.runtime_context)
                .await
                .unwrap(),
        );
        state.configured.store(Arc::new(Some(ConfiguredSupergraph {
            _owner: second_owner,
            snapshot: second_snapshot,
            runtime: second_runtime,
        })));

        let selected = state.select_supergraph(&req).await.unwrap().unwrap();
        assert_eq!(selected.snapshot.cache_id, first_id);
        assert!(selected.snapshot.is_retired());
    }

    #[ntex::test]
    async fn eleventh_unique_supergraph_evicts_the_first() {
        let state = test_schema_state();
        let owners: Vec<Arc<Supergraph>> = (0..11).map(|_| test_owner()).collect();

        for owner in &owners[..10] {
            state.resolve_runtime(&owner.snapshot()).await.unwrap();
        }
        assert_eq!(
            state.runtime_cache.lock().unwrap().len(),
            state.runtime_cache_max_size
        );

        state.resolve_runtime(&owners[10].snapshot()).await.unwrap();

        let entries = state.runtime_cache.lock().unwrap();
        assert_eq!(entries.len(), state.runtime_cache_max_size);
        assert!(!entries.iter().any(|(id, _)| *id == owners[0].cache_id));
        assert!(entries.iter().any(|(id, _)| *id == owners[10].cache_id));
    }

    #[ntex::test]
    async fn configured_runtime_cache_limit_evicts_oldest() {
        let mut state = test_schema_state();
        state.runtime_cache_max_size = 2;
        let owners: Vec<_> = (0..3).map(|_| test_owner()).collect();
        for owner in &owners {
            state.resolve_runtime(&owner.snapshot()).await.unwrap();
        }
        let entries = state.runtime_cache.lock().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(!entries.iter().any(|(id, _)| *id == owners[0].cache_id));
    }

    #[ntex::test]
    async fn zero_runtime_cache_limit_rebuilds_plugin_runtime() {
        let mut state = test_schema_state();
        state.runtime_cache_max_size = 0;
        let owner = test_owner();
        let first = state.resolve_runtime(&owner.snapshot()).await.unwrap();
        let second = state.resolve_runtime(&owner.snapshot()).await.unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        assert!(state.runtime_cache.lock().unwrap().is_empty());
    }

    #[ntex::test]
    async fn cache_hits_do_not_refresh_fifo_order() {
        let state = test_schema_state();
        let first = test_owner();
        let second = test_owner();

        state.resolve_runtime(&first.snapshot()).await.unwrap();
        state.resolve_runtime(&second.snapshot()).await.unwrap();
        state.resolve_runtime(&first.snapshot()).await.unwrap();

        let entries = state.runtime_cache.lock().unwrap();
        assert_eq!(entries.front().unwrap().0, first.cache_id);
    }

    #[ntex::test]
    async fn dropping_owner_marks_snapshot_retired_without_a_cleanup_task() {
        let state = test_schema_state();
        let owner = test_owner();
        let snapshot = owner.snapshot();

        state.resolve_runtime(&snapshot).await.unwrap();

        drop(owner);

        // this isolated state deliberately has no cleanup task, so retirement is observable
        // while the bounded cache entry remains until FIFO eviction
        assert!(snapshot.is_retired());
        assert_eq!(state.runtime_cache.lock().unwrap().len(), 1);
    }

    #[ntex::test]
    async fn cleanup_task_removes_cache_entry_once_owner_retires() {
        let mut state = test_schema_state();
        let runtime_cache = state.runtime_cache.clone();
        let (cleanup_tx, cleanup_rx) = mpsc::unbounded_channel();
        state.runtime_cache_cleanup = Some(cleanup_tx);

        let task = RuntimeCacheCleanupTask {
            runtime_cache: runtime_cache.clone(),
            registrations: tokio::sync::Mutex::new(cleanup_rx),
        };
        let cancel = CancellationToken::new();
        let task_handle = ntex::rt::spawn({
            let cancel = cancel.clone();
            async move { task.run(cancel).await }
        });

        let owner = test_owner();
        let snapshot = owner.snapshot();
        state.resolve_runtime(&snapshot).await.unwrap();
        assert_eq!(runtime_cache.lock().unwrap().len(), 1);

        drop(owner);

        // cleanup runs asynchronously - poll briefly instead of assuming an immediate removal
        for _ in 0..100 {
            if runtime_cache.lock().unwrap().is_empty() {
                break;
            }
            ntex::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(runtime_cache.lock().unwrap().is_empty());

        cancel.cancel();
        let _ = task_handle.await;
    }

    /// an `Evicted` message must drop the stale waiter for that id, so that if the same id
    /// is registered again later (e.g. FIFO evicted then the owner retires far later), the
    /// new registration gets its own live waiter instead of being silently swallowed by
    /// leftover dedup state from the evicted registration
    #[ntex::test]
    async fn evicted_message_lets_the_same_id_be_registered_again() {
        let owner = test_owner();
        let cache_id = owner.cache_id;
        let runtime = Arc::new(
            RouterSupergraphRuntime::build(
                &owner.snapshot(),
                &RouterSupergraphRuntimeContext {
                    event_providers: Default::default(),
                    telemetry: Arc::new(TelemetryContext::from_propagation_config(
                        &Default::default(),
                        &Default::default(),
                    )),
                    cache: Default::default(),
                    callback_subscriptions: Arc::new(DashMap::new()),
                    callback: None,
                    persisted_documents_background_tasks:
                        crate::pipeline::persisted_documents::PersistedDocumentsBackgroundTasks::new()
                            .0,
                    hive_usage_reporting_background_tasks:
                        crate::pipeline::usage_reporting::HiveUsageReportingBackgroundTasks::new()
                            .0,
                    hive: None,
                    storage_manager: Arc::new(StorageManager::new(&Default::default()).unwrap()),
                    graphql_endpoint: "/graphql".to_string(),
                    in_process: false,
                },
            )
            .await
            .unwrap(),
        );
        let cell = Arc::new(RouterSupergraphRuntimeCell::new());
        assert!(cell.set(runtime).is_ok());
        let runtime_cache: Arc<RouterSupergraphRuntimeCache> =
            Arc::new(Mutex::new(VecDeque::from([(cache_id, cell)])));

        let (cleanup_tx, cleanup_rx) = mpsc::unbounded_channel();
        let task = RuntimeCacheCleanupTask {
            runtime_cache: runtime_cache.clone(),
            registrations: tokio::sync::Mutex::new(cleanup_rx),
        };
        let cancel = CancellationToken::new();
        let task_handle = ntex::rt::spawn({
            let cancel = cancel.clone();
            async move { task.run(cancel).await }
        });

        // register a watcher for `cache_id` whose token never fires, then evict it - the fix
        // must drop this waiter rather than leave it dormant
        let stale_retirement = CancellationToken::new();
        cleanup_tx
            .send(RuntimeCacheCleanupMessage::Registered(
                cache_id,
                stale_retirement.clone(),
            ))
            .unwrap();
        cleanup_tx
            .send(RuntimeCacheCleanupMessage::Evicted(cache_id))
            .unwrap();

        // register the same id again (as if it were reinserted later) with a token that *does*
        // fire - if the stale waiter's dedup entry wasn't cleared by eviction, this registration
        // would be silently dropped as a "duplicate" and the entry would never be removed
        let live_retirement = CancellationToken::new();
        cleanup_tx
            .send(RuntimeCacheCleanupMessage::Registered(
                cache_id,
                live_retirement.clone(),
            ))
            .unwrap();

        live_retirement.cancel();

        for _ in 0..100 {
            if runtime_cache.lock().unwrap().is_empty() {
                break;
            }
            ntex::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            runtime_cache.lock().unwrap().is_empty(),
            "entry was not removed - the re-registration was likely swallowed as a stale duplicate"
        );

        cancel.cancel();
        let _ = task_handle.await;
    }
}
