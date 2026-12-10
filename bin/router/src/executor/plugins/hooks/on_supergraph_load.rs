use std::ops::Deref;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::config::{
    cache::SupergraphCacheOverrides, demand_control::DemandControlConfig,
    error_masking::ErrorMaskingConfig, headers::HeadersConfig,
    override_labels::OverrideLabelsConfig, override_subgraph_urls::OverrideSubgraphUrlsConfig,
    persisted_documents::PersistedDocumentsConfig, subscriptions::SupergraphSubscriptionsConfig,
    traffic_shaping::SupergraphTrafficShapingConfig, HiveRouterConfig,
};
use crate::query_planner::consumer_schema::ConsumerSchema;
use crate::query_planner::fast::FastSchema;
use crate::query_planner::planner::QueryPlannerOptions;
use crate::query_planner::state::supergraph_state::SupergraphState;
use crate::query_planner::utils::parsing::safe_parse_schema;
use crate::telemetry::{error::TelemetryError, utils::resolve_value_or_expression};
use graphql_tools::static_graphql::schema::Document;
use tokio_util::sync::CancellationToken;

use crate::executor::schema_filter::{filter_document, SchemaElement};
use crate::executor::schema_view::SchemaView;

use crate::executor::{
    introspection::schema::{SchemaMetadata, SchemaWithMetadata},
    plugin_trait::{EndHookPayload, FromGraphQLErrorToResponse, StartHookPayload},
    response::graphql_error::GraphQLError,
};

pub struct PublicSchema {
    /// The AST of the public schema document exposed by the router.
    pub document: Arc<Document>,
    /// The SDL string of the public schema document exposed by the router.
    pub sdl: Arc<str>,
}

/// Errors that can occur while constructing a schema-only [`Supergraph`].
#[derive(Debug, thiserror::Error)]
pub enum SupergraphBuildError {
    #[error("Failed to parse supergraph SDL: {0}")]
    ParseError(#[from] graphql_tools::parser::schema::ParseError),
    #[error("Failed to load the supergraph into the query planner: {0}")]
    PlannerError(String),
}

/// Monotonically increasing id allocated to each constructed supergraph.
static NEXT_SUPERGRAPH_DATA_ID: AtomicU64 = AtomicU64::new(0);

/// Immutable configuration whose meaning belongs to one supergraph generation.
///
/// Plugins can inherit the router's graph-bound settings with
/// `SupergraphOptions::try_from(payload.router_config())?`, then override individual fields.
/// The conversion resolves the Hive telemetry target expression and leaves cache overrides
/// unset so they inherit the router's `cache.supergraph` limits.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct SupergraphOptions {
    pub query_planner: QueryPlannerOptions,
    pub traffic_shaping: SupergraphTrafficShapingConfig,
    pub override_subgraph_urls: OverrideSubgraphUrlsConfig,
    pub headers: HeadersConfig,
    pub override_labels: OverrideLabelsConfig,
    pub demand_control: Option<DemandControlConfig>,
    pub subscriptions: SupergraphSubscriptionsConfig,
    pub error_masking: ErrorMaskingConfig,
    pub persisted_documents: PersistedDocumentsConfig,
    pub hive_target: Option<String>,
    /// Cache limits for this supergraph.
    /// Anything left unset inherits the router config's `cache.supergraph` value.
    pub cache: SupergraphCacheOverrides,
    /// Validate operations with `pipeline::validation::fast` instead of graphql-tools. Requests
    /// whose plugins change the schema, the document or the rules graphql-tools validates with
    /// still go through graphql-tools.
    pub fast_validation: bool,
}

impl TryFrom<&HiveRouterConfig> for SupergraphOptions {
    type Error = TelemetryError;

    fn try_from(config: &HiveRouterConfig) -> Result<Self, Self::Error> {
        let hive_target = config
            .telemetry
            .hive
            .as_ref()
            .and_then(|hive| hive.target.as_ref())
            .map(|target| resolve_value_or_expression(target, "Hive Telemetry target"))
            .transpose()?;

        Ok(Self {
            query_planner: QueryPlannerOptions {
                arguments_to_variables: config.query_planner.arguments_to_variables,
                entity_reuse: config.traffic_shaping.entity_reuse,
                defer: config.defer.enabled,
                experimental_abstract_type_folding: config
                    .query_planner
                    .experimental_abstract_type_folding,
                allow_expose: config.query_planner.allow_expose,
                max_aliases_per_request: config.traffic_shaping.all.max_aliases_per_request,
                subgraph_max_aliases_per_request: config
                    .traffic_shaping
                    .subgraphs
                    .iter()
                    .filter_map(|(name, subgraph)| {
                        Some((name.clone(), subgraph.max_aliases_per_request?))
                    })
                    .collect(),
            },
            traffic_shaping: (&config.traffic_shaping).into(),
            override_subgraph_urls: config.override_subgraph_urls.clone(),
            headers: config.headers.clone(),
            override_labels: config.override_labels.clone(),
            demand_control: config.demand_control.clone(),
            subscriptions: (&config.subscriptions).into(),
            error_masking: config.error_masking.clone(),
            persisted_documents: config.persisted_documents.clone(),
            hive_target,
            // configured supergraph inherits `cache.supergraph` by default
            cache: Default::default(),
            fast_validation: true,
        })
    }
}

/// The schema and immutable graph-bound options shared by a [`Supergraph`] owner and every
/// [`SupergraphSnapshot`] cloned from it. Never constructed directly; always reached through the
/// owner or a snapshot.
pub struct SupergraphData {
    /// Human-readable name of this supergraph, chosen by the owner of the supergraph (router or cusotm plugin).
    ///
    /// Plugins serving several supergraphs should give each variant a distinct, stable name.
    ///
    /// It is used for observability only:
    /// request summary log line, the `hive.supergraph.name` span
    /// attribute, and the `supergraph.name` metric label.
    pub name: Arc<str>,
    /// Process-unique id allocated once per constructed supergraph. Never reused, so a later
    /// instance cannot reuse an earlier runtime or join its in-flight request deduplication,
    /// even when both have identical consumer schemas.
    pub cache_id: u64,
    pub options: SupergraphOptions,
    pub metadata: Arc<SchemaMetadata>,
    /// The supergraph's types, subgraphs and keys, as normalization and the executor read them
    pub supergraph_state: Arc<SupergraphState>,
    /// What clients see of the supergraph
    pub consumer_schema: Arc<ConsumerSchema>,
    pub supergraph_schema: Arc<Document>,
    pub public_schema: PublicSchema,
    /// The query planner's view of the supergraph
    pub fast_planner: FastSchema,
    /// The consumer schema the way `pipeline::validation::fast` reads it, see `SupergraphOptions::fast_validation`.
    pub fast_validation: Option<crate::pipeline::validation::fast::Schema>,
}

impl SupergraphData {
    /// A new supergraph built from this one (an owner or a snapshot of one), without the types,
    /// fields, arguments, input fields and enum values `keep` says no to, and without what
    /// removing them leaves dangling. It builds a planner and a public schema, as costly as
    /// loading a supergraph: cache the result. See [`SchemaElement`].
    ///
    /// ```ignore
    /// let beta_off = supergraph.filter(|element| {
    ///     element
    ///         .directives()
    ///         .get("feature")
    ///         .and_then(|feature| feature.argument("name")?.as_str())
    ///         != Some("beta")
    /// })?;
    /// payload.set_supergraph(Arc::new(beta_off));
    /// ```
    pub fn filter<F>(&self, keep: F) -> Result<Supergraph, SupergraphBuildError>
    where
        F: FnMut(&SchemaElement<'_>) -> bool,
    {
        self.filter_with(Arc::clone(&self.name), self.options.clone(), keep)
    }

    /// [`filter`](Self::filter), with a name and options of its own for the new supergraph
    pub fn filter_with<F>(
        &self,
        name: impl Into<Arc<str>>,
        options: SupergraphOptions,
        keep: F,
    ) -> Result<Supergraph, SupergraphBuildError>
    where
        F: FnMut(&SchemaElement<'_>) -> bool,
    {
        let document = filter_document(&self.supergraph_schema, keep);
        Supergraph::from_document(name, document, options)
    }
}

/// A cheap, read-only snapshot of a [`Supergraph`] owner: the schema-derived data plus a clone
/// of the owner's retirement token. Holding a snapshot keeps the schema-derived data alive, but
/// never keeps the owner `Arc<Supergraph>` itself alive.
#[derive(Clone)]
pub struct SupergraphSnapshot {
    data: Arc<SupergraphData>,
    retirement: Arc<CancellationToken>,
}

impl Deref for SupergraphSnapshot {
    type Target = SupergraphData;

    fn deref(&self) -> &Self::Target {
        &self.data
    }
}

impl SupergraphSnapshot {
    /// Whether the owner this snapshot was taken from has since been retired (dropped or
    /// replaced). Ordinary in-flight requests holding a snapshot are unaffected by retirement;
    /// this is meant for subscription producers and long-lived connections deciding whether to
    /// keep accepting new work from this snapshot.
    #[inline]
    pub fn is_retired(&self) -> bool {
        self.retirement.is_cancelled()
    }

    /// Resolves once the owner this snapshot was taken from is retired. Resolves immediately if
    /// it already was.
    #[inline]
    pub async fn retired(&self) {
        self.retirement.cancelled().await
    }

    /// A clone of the retirement token, for callers (e.g. subscription pumps) that need to hold
    /// onto it independently of the rest of the snapshot.
    #[inline]
    pub fn retirement_token(&self) -> CancellationToken {
        CancellationToken::clone(&self.retirement)
    }
}

/// The owner handle for one constructed supergraph. Plugins and the router's configured source
/// retain `Arc<Supergraph>` while a supergraph remains selectable for new requests. It contains
/// schema-derived data and immutable graph-bound configuration. Live router infrastructure such as
/// clients, caches, storage runtimes, and telemetry agents is built separately from a
/// [`SupergraphSnapshot`].
///
/// When the last `Arc<Supergraph>` reference drops, [`Drop`] publishes retirement: every
/// [`SupergraphSnapshot`] taken from it observes this (immediately, or later via
/// [`SupergraphSnapshot::retired`]), without that observation delaying or being delayed by the
/// owner's drop.
pub struct Supergraph {
    data: Arc<SupergraphData>,
    retirement: Arc<CancellationToken>,
}

impl Deref for Supergraph {
    type Target = SupergraphData;

    fn deref(&self) -> &Self::Target {
        &self.data
    }
}

impl Drop for Supergraph {
    fn drop(&mut self) {
        self.retirement.cancel();
    }
}

impl From<&Supergraph> for SupergraphSnapshot {
    fn from(val: &Supergraph) -> Self {
        SupergraphSnapshot {
            data: val.data.clone(),
            retirement: Arc::clone(&val.retirement),
        }
    }
}

impl Supergraph {
    /// Same as [`Self::from_sdl`], but takes an already-parsed supergraph document.
    pub fn from_document(
        name: impl Into<Arc<str>>,
        document: Document,
        options: SupergraphOptions,
    ) -> Result<Self, SupergraphBuildError> {
        let supergraph_state = Arc::new(SupergraphState::new(&document));
        let consumer_schema = Arc::new(ConsumerSchema::new_from_supergraph(
            &document,
            options.query_planner.defer,
        ));
        let metadata = Arc::new(SchemaMetadata {
            entity_keys: Arc::clone(&supergraph_state.entity_keys),
            ..consumer_schema.schema_metadata()
        });

        let public_schema = PublicSchema {
            document: consumer_schema.document.clone(),
            sdl: Arc::<str>::from(consumer_schema.document.to_string()),
        };

        let fast_planner = FastSchema::new(document.to_string())
            .map_err(SupergraphBuildError::PlannerError)?
            .with_abstract_type_folding(options.query_planner.experimental_abstract_type_folding);

        let fast_validation = options
            .fast_validation
            .then(|| crate::pipeline::validation::fast::Schema::new(&consumer_schema.document));

        let cache_id = NEXT_SUPERGRAPH_DATA_ID
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .expect("supergraph id space exhausted");
        let data = SupergraphData {
            name: name.into(),
            cache_id,
            options,
            metadata,
            supergraph_state,
            consumer_schema,
            supergraph_schema: Arc::new(document),
            public_schema,
            fast_planner,
            fast_validation,
        };

        Ok(Self {
            data: Arc::new(data),
            retirement: Arc::new(CancellationToken::new()),
        })
    }

    pub fn from_sdl(
        name: impl Into<Arc<str>>,
        sdl: &str,
        options: SupergraphOptions,
    ) -> Result<Self, SupergraphBuildError> {
        Self::from_document(name, safe_parse_schema(sdl)?, options)
    }

    /// Takes a cheap, read-only snapshot of this owner's schema-derived data plus a clone of its
    /// retirement token. Store this in request extensions and caches - never the owner itself.
    pub fn snapshot(&self) -> SupergraphSnapshot {
        self.into()
    }
}

pub type OnSupergraphLoadResult = Result<Supergraph, GraphQLError>;

pub struct OnSupergraphLoadStartHookPayload {
    /// A snapshot of the configured supergraph currently in use by the router, before loading
    /// the new one. `None` before the first supergraph has finished loading.
    pub current_supergraph_data: Option<SupergraphSnapshot>,
    /// The parsed AST of the new supergraph schema being loaded by the router.
    /// Plugins can modify this document before planner and runtime construction. The modified
    /// document is used for the rest of the configured load process.
    pub new_ast: Document,
}

impl OnSupergraphLoadStartHookPayload {
    /// The new supergraph's types, fields and directives, see [`SchemaView`]
    pub fn schema(&self) -> SchemaView<'_> {
        SchemaView::new(&self.new_ast)
    }
}

impl StartHookPayload<OnSupergraphLoadEndHookPayload, OnSupergraphLoadResult>
    for OnSupergraphLoadStartHookPayload
{
}

pub type OnSupergraphLoadStartHookResult<'exec> = crate::executor::plugin_trait::StartHookResult<
    'exec,
    OnSupergraphLoadStartHookPayload,
    OnSupergraphLoadEndHookPayload,
    OnSupergraphLoadResult,
>;

pub struct OnSupergraphLoadEndHookPayload {
    /// The new supergraph data that is generated from loading the new supergraph schema.
    pub new_supergraph: Supergraph,
}

impl EndHookPayload<OnSupergraphLoadResult> for OnSupergraphLoadEndHookPayload {}

pub type OnSupergraphLoadEndHookResult = crate::executor::plugin_trait::EndHookResult<
    OnSupergraphLoadEndHookPayload,
    OnSupergraphLoadResult,
>;

impl FromGraphQLErrorToResponse for OnSupergraphLoadResult {
    fn from_graphql_error_to_response(error: GraphQLError, _status_code: http::StatusCode) -> Self {
        Err(error)
    }
}
