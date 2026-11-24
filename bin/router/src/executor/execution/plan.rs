use super::context::{
    collect_context_entities, unalias_response, AliasedRequests, Collected, ContextGroup,
    EntityRef, TargetEntities,
};
use crate::plugins::plugin_context::OwnedPluginRequestState;
use crate::query_planner::ast::defer::{DeferId, DeferLayout};
use crate::query_planner::planner::plan_nodes::defer::{defer_display_plan, part_of_fetch};
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::vec;

use crate::query_planner::ast::operation::{ContextAliasTemplate, SubgraphFetchOperation};
use crate::query_planner::planner::plan_nodes::dependencies::{plan_fetches, PlanSchedule};
use crate::query_planner::planner::plan_nodes::{
    BatchFetchNode, ConditionGroup, CustomScalarPaths, FetchContext, FetchNode, FlattenNode,
    OperationDigest, ResponsePathRef, UnbatchedFetch,
};
use crate::query_planner::{
    ast::operation::OperationDefinition,
    planner::plan_nodes::{
        EntityBatch, EntityBatchAlias, FetchRewrite, FlattenNodePath, PlanNode, QueryPlan,
    },
    state::supergraph_state::OperationKind,
};
use crate::telemetry::logging::{summary, targets};
use crate::telemetry::metrics::graphql_metrics::GraphQLErrorMetricsRecorder;
use crate::telemetry::traces::spans::graphql::{
    GraphQLOperationSpan, GraphQLSpanOperationIdentity, GraphQLSubgraphOperationSpan,
};
use crate::telemetry::traces::spans::observed_error::ObservedError;
use ahash::{HashMap as AHashMap, HashMapExt};
use futures::TryFutureExt;
use futures::{
    future::{join, ready, BoxFuture, Join, Ready},
    stream::{BoxStream, FuturesUnordered},
    FutureExt, StreamExt,
};
use http::{HeaderMap, StatusCode};
use serde::Serialize;
use smallvec::{smallvec, SmallVec};
use sonic_rs::{JsonValueTrait, ValueRef};
use tracing::{debug, error, warn, Instrument};

use crate::executor::execution::client_request_details::OperationDetails;
use crate::executor::execution::demand_control::subgraph_response_tracker::SubgraphResponseCostTracker;
use crate::executor::execution::demand_control::DemandControlExecutionContext;
use crate::executor::execution::entity_reuse::{self, Copies};
use crate::executor::execution::error_masking::ErrorMaskingRuntime;
use crate::executor::execution::operation_name::OperationNameFactory;
use crate::executor::executors::common::ConnectionFingerprint;
use crate::executor::headers::cache_control;
use crate::executor::{
    execution::{
        client_request_details::ClientRequestDetails,
        error::{
            IntoPlanExecutionError, LazyPlanContext, PlanExecutionError, PlanExecutionErrorKind,
        },
        jwt_forward::JwtAuthForwardingPlan,
        rewrites::FetchRewriteExt,
    },
    execution_context::ExecutionContext,
    executors::{
        common::{SubgraphExecutionRequest, SubgraphRequestExtensions},
        map::SubgraphExecutorMap,
    },
    extensions::{aggregator::apply_subgraph_extensions, plan::ExtensionsPlan},
    headers::{
        plan::HeaderRulesPlan,
        request::modify_subgraph_request_headers,
        response::{apply_subgraph_response_headers, ResponseHeaderAggregator, ResponseHeaderSink},
    },
    hooks::{
        on_execute::{
            DemandControlCost, DemandControlEstimatedCost, OnExecuteEndHookPayload,
            OnExecuteEndHookResult, OnExecuteResponse, OnExecuteStartHookPayload,
        },
        on_graphql_error::handle_graphql_errors_with_plugins,
    },
    introspection::{
        resolve::{resolve_introspection, IntrospectionContext},
        schema::SchemaMetadata,
    },
    plugin_context::PluginRequestState,
    plugin_trait::{EarlyHTTPResponse, EndControlFlow, RouterPluginBoxed, StartControlFlow},
    plugins::hooks,
    projection::{
        defer::{is_part_path, DeferGroup, DeferPlans, IncrementalFormat, IncrementalWriter},
        error::ProjectionError,
        plan::ProjectionPlan,
        response::{done_root_fields_null_data, project_by_operation},
    },
    response::{
        graphql_error::{GraphQLError, GraphQLErrorPath, GraphQLErrorPathSegment},
        merge::{deep_merge, deep_merge_from, EntityMerger},
        subgraph_response::SubgraphResponse,
        value::Value,
    },
    utils::traverse::traverse_and_callback_mut,
};
use crate::query_planner::state::entity_keys::KeysByType;
use crate::response_cache::{
    cache_tag_strings, entity_hits_response,
    key::CacheKeyPair,
    key::FetchKind,
    key::KeyBuilder,
    policy::{IndexSet, SubgraphPolicy},
    root_hit_response,
    tags::{representation_entity_tags, write_canonical, RootTagPlan, Tag, UnmatchedTags},
    EntityMiss, FetchCachePlans, HitLabels, JobCache, RequestCache, RootMiss, SupergraphCache,
};

pub type VariablesMap = HashMap<String, sonic_rs::Value>;

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionResultExtensions<'exec> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query_plan: Option<&'exec QueryPlan>,

    #[serde(flatten)]
    pub extensions: HashMap<String, sonic_rs::Value>,
}

impl ExecutionResultExtensions<'_> {
    pub fn is_empty(&self) -> bool {
        self.query_plan.is_none() && self.extensions.is_empty()
    }
}

#[derive(Clone, Debug, Default)]
pub struct CoerceVariablesPayload {
    pub variables_map: Option<VariablesMap>,
}

impl CoerceVariablesPayload {
    /// All coerced variables, including any defaults applied during coercion.
    pub fn variables(&self) -> Option<&VariablesMap> {
        self.variables_map.as_ref()
    }

    /// The coerced value of `name`, including any default applied during coercion.
    pub fn variable(&self, name: &str) -> Option<&sonic_rs::Value> {
        self.variables().and_then(|vars| vars.get(name))
    }

    pub fn variable_equals_true(&self, name: &str) -> bool {
        self.variable(name)
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
    }
}

pub struct QueryPlanExecutionOpts<'exec> {
    pub query_plan: &'exec QueryPlan,
    pub operation_for_plan: Arc<OperationDefinition>,
    pub projection_plan: Arc<ProjectionPlan>,
    pub headers_plan: Arc<HeaderRulesPlan>,
    pub extensions_plan: Arc<ExtensionsPlan>,
    pub variable_values: Arc<CoerceVariablesPayload>,
    pub extensions: ExecutionResultExtensions<'exec>,
    pub client_request: Arc<ClientRequestDetails<'exec>>,
    pub introspection_context: Arc<IntrospectionContext>,
    pub operation_type_name: String,
    pub operation_kind: OperationKind,
    pub executors: Arc<SubgraphExecutorMap>,
    pub jwt_auth_forwarding: Option<Arc<JwtAuthForwardingPlan>>,
    pub graphql_error_recorder: Option<GraphQLErrorMetricsRecorder>,
    pub demand_control_context: Option<Arc<DemandControlExecutionContext>>,
    pub initial_errors: Vec<GraphQLError>,
    pub span: GraphQLOperationSpan,
    pub plugin_req_state: Option<PluginRequestState<'exec>>,
    pub operation_name_factory: OperationNameFactory,
    pub response_header_sink: ResponseHeaderSink,
    pub error_masking_runtime: Arc<Option<ErrorMaskingRuntime>>,
    pub connection_fingerprint: Option<ConnectionFingerprint>,
    /// Set when the operation has an active `@defer` and the client takes an incremental response.
    pub defer: Option<DeferExecution>,
    pub response_cache: Option<SupergraphCache>,
}

#[derive(Clone)]
pub struct DeferExecution {
    pub plans: Arc<DeferPlans>,
    pub format: IncrementalFormat,
    /// The same plan as `query_plan`, owned, the deferred passes outlive the request handler.
    pub query_plan: Arc<QueryPlan>,
    /// The deferred parts the plan's fetches are for.
    pub layout: Arc<DeferLayout>,
    /// When the request times out, `None` when it doesn't.
    pub deadline: Option<std::time::Instant>,
}

impl DeferExecution {
    /// The plan as it's shown when exposed, with `Defer` nodes. Only built when it's shown.
    pub fn display_plan(&self) -> QueryPlan {
        defer_display_plan(&self.query_plan, &self.layout)
    }
}

pub struct PlanSubscriptionOutput {
    pub body: BoxStream<'static, Vec<u8>>,
    pub error_count: usize,
}

pub enum QueryPlanExecutionResult {
    Single(PlanExecutionOutput),
    Stream(PlanSubscriptionOutput),
    /// An incremental (`@defer`) response, the primary part first.
    Parts(PlanPartsOutput),
}

/// An incremental response: its first part, already run, and the parts after it. `error_count`
/// adds up the errors of the parts as they go out.
pub struct PlanPartsOutput {
    pub head: PartsHead,
    pub rest: BoxStream<'static, Vec<u8>>,
    pub error_count: Arc<AtomicUsize>,
}

/// The first item of an incremental response: the primary part, a plugin's response or a
/// failure.
#[derive(Default)]
pub struct PartsHead {
    pub body: Vec<u8>,
    /// The status of the response head. `on_graphql_error` can change it for the primary part,
    /// like for a regular response. Later parts can't, the head is out by then.
    pub status: StatusCode,
    /// The body is a plugin's answer from `on_execute`, not a part. It goes out as a regular
    /// response, the way it would without `@defer`.
    pub plugin_response: bool,
}

/// What the stream of [`execute_deferred`] gives: the head first, then the parts after it.
enum DeferredItem {
    Head(PartsHead),
    Part(Vec<u8>),
}

#[derive(Default)]
pub struct PlanExecutionOutput {
    pub body: Vec<u8>,
    pub error_count: usize,
    pub status_code: StatusCode,
}

#[derive(Serialize)]
pub struct FailedExecutionResult {
    pub errors: Vec<GraphQLError>,
}

impl FailedExecutionResult {
    pub fn serialize(&self) -> Vec<u8> {
        sonic_rs::to_vec(&self).unwrap_or_else(|err| {
            // should never happen. result should always serialize - but hey, no unwraps
            error!(target: targets::CORE, error = ?err, "Failed to serialize pipeline error to response");

            sonic_rs::to_vec(&FailedExecutionResult {
                errors: vec![GraphQLError::from_message_and_code(
                    "Failed to serialize error response",
                    "INTERNAL_SERVER_ERROR",
                )],
            })
            .unwrap()
        })
    }
}

#[inline]
fn serialize_masked_failure(
    mut error: GraphQLError,
    error_masking_runtime: &Option<ErrorMaskingRuntime>,
) -> Vec<u8> {
    if let Some(runtime) = error_masking_runtime {
        runtime.apply(&mut error);
    }
    FailedExecutionResult {
        errors: vec![error],
    }
    .serialize()
}

fn early_http_response_into_execution_output(
    response: EarlyHTTPResponse,
    response_header_sink: &ResponseHeaderSink,
) -> PlanExecutionOutput {
    if !response.headers.is_empty() {
        response_header_sink.store(ResponseHeaderAggregator::from_http_headers(
            &response.headers,
        ));
    }

    PlanExecutionOutput {
        body: response.body,
        error_count: 0,
        status_code: response.status_code,
    }
}

#[inline]
fn log_plan_execution_error(error: &PlanExecutionError) {
    if let Some(subgraph_name) = error.subgraph_name() {
        error!(
            target: targets::GRAPHQL_EXECUTION,
            subgraph = ?subgraph_name,
            error = ?error,
            "Error executing step",
        );
    } else {
        error!(
            target: targets::GRAPHQL_EXECUTION,
            error = ?error,
            "Error executing step",
        );
    }
}

pub async fn execute_query_plan<'exec>(
    mut opts: QueryPlanExecutionOpts<'exec>,
) -> Result<QueryPlanExecutionResult, PlanExecutionError> {
    // subscription
    if let Some((sub, query_plan)) = opts.query_plan.split_subscription() {
        // the primary (fetch node) of the subscription is the
        // subscription destination, we execute it first and it
        // would give us back a stream of results
        let fetch_node = &sub.primary;

        // the rest of the plan, for entity resolution after each subscription event
        let query_plan: Arc<QueryPlan> = Arc::new(query_plan);

        // we perform a regular subgraph request to the subscription subgraph
        // the only difference is that we get back a stream of results
        let mut headers_map = HeaderMap::new();
        modify_subgraph_request_headers(
            &opts.headers_plan,
            &fetch_node.service_name,
            &opts.client_request,
            &mut headers_map,
        )
        .with_plan_context(LazyPlanContext {
            subgraph_name: || Some(fetch_node.service_name.to_string()),
            affected_path: || None,
        })?;
        let variable_refs = select_fetch_variables(
            &opts.variable_values.variables_map,
            fetch_node.variable_usages.as_ref(),
        );

        let mut subgraph_request = SubgraphExecutionRequest {
            query: &fetch_node.operation.document_str,
            document_name_write_pos: fetch_node.operation.name_write_position,
            dedupe: false,
            operation_name: opts
                .operation_name_factory
                .generate(&fetch_node.service_name, fetch_node.id),
            variables: variable_refs,
            headers: headers_map,
            raw_variable_values: None,
            extensions: None,
            custom_scalar_paths: fetch_node.custom_scalar_paths.as_ref(),
            response_shape: fetch_node.operation.response_shape.as_deref(),
            connection_fingerprint: opts.connection_fingerprint,
            query_hash: Some((
                &fetch_node.operation.document_str,
                fetch_node.operation.query_hash(),
            )),
            is_query: false,
        };

        // TODO: otel instrumentation and stuff
        // let subgraph_operation_span = GraphQLSubgraphOperationSpan::new(
        //     fetch_node.service_name.as_str(),
        //     &fetch_node.operation.document_str,
        // );
        // subgraph_operation_span.record_operation_identity(GraphQLSpanOperationIdentity {
        //     name: subgraph_request.operation_name,
        //     operation_type: match fetch_node.operation_kind {
        //         Some(OperationKind::Query) | None => "query",
        //         Some(OperationKind::Mutation) => "mutation",
        //         Some(OperationKind::Subscription) => "subscription",
        //     },
        //     client_document_hash: fetch_node.operation.hash.to_string().as_str(),
        // });

        if let Some(jwt_forwarding_plan) = &opts.jwt_auth_forwarding {
            subgraph_request.add_request_extensions_field(
                jwt_forwarding_plan.extension_field_name.clone(),
                jwt_forwarding_plan.extension_field_value.clone(),
            );
        }

        let mut response_stream = opts
            .executors
            .subscribe(
                &fetch_node.service_name,
                subgraph_request,
                &opts.client_request,
            )
            .await
            .with_plan_context(LazyPlanContext {
                subgraph_name: || Some(fetch_node.service_name.to_string()),
                affected_path: || None,
            })?;
        // clone all necessary data from the context for usage in the stream.
        // the stream will move all of these values inside its closure
        let subgraph_name: String = fetch_node.service_name.clone();
        let client_method = opts.client_request.method.clone();
        let client_url = opts.client_request.url.clone();
        let client_headers = opts.client_request.headers.clone();
        let client_operation_name = opts.client_request.operation.name.map(|s| s.to_string());
        let client_operation_query = opts.client_request.operation.query.to_string();
        let client_operation_kind = opts.client_request.operation.kind;
        let client_jwt = opts.client_request.jwt.clone();
        let client_path_params = opts.client_request.path_params.into_owned();
        let response_header_sink = opts.response_header_sink.clone();
        let error_masking_runtime = opts.error_masking_runtime.clone();

        let operation_name_factory = opts.operation_name_factory.clone();

        let body_stream = Box::pin(async_stream::stream! {
            while let Some(stream_result) = response_stream.next().await {
                let response = match stream_result.with_plan_context(LazyPlanContext {
                                subgraph_name: || Some(subgraph_name.to_string()),
                                affected_path: || None,
                            }) {
                    Ok(response) => response,
                    // NOTE: I thought about going one way up and having the
                    // PlanSubscriptionOutput.body be a `Result<Vec<u8>, SubgraphExecutorError>`
                    // but that would put the burden on the caller to handle errors that are
                    // internal to the execution of the query plan (subgraph executor errors).
                    // furthermore, we want to always act on those errors the same way (stream and stop,
                    // read below) and not allow the caller to decide and potentially decide wrong
                    Err(ref err) => {
                        // not a fatal error, but stream it and stop.
                        // it's not fatal because the subgraph might recover and send more
                        // events if the subgraph error is a network error. but we fail and stop
                        // just to be on the safe side and avoid infinite error streaming because
                        // we cannot guarantee that the subgraph will recover and clients might
                        // simply ignore errors wasting the router's resources
                        log_plan_execution_error(err);
                        yield serialize_masked_failure(err.into(), error_masking_runtime.as_ref());
                        return;
                    }
                };
                let mut initial_errors = opts.initial_errors.clone();
                if let Some(new_errors) = response.errors {
                    initial_errors.extend(new_errors);
                }
                let opts = QueryPlanExecutionOpts {
                    query_plan: &query_plan,
                    operation_for_plan: opts.operation_for_plan.clone(),
                    projection_plan: opts.projection_plan.clone(),
                    headers_plan: opts.headers_plan.clone(),
                    extensions_plan: opts.extensions_plan.clone(),
                    variable_values: opts.variable_values.clone(),
                    extensions: ExecutionResultExtensions::default(),
                    client_request: ClientRequestDetails {
                        method: &client_method,
                        url: &client_url,
                        headers: client_headers.clone(),
                        operation: OperationDetails {
                            query: &client_operation_query,
                            name: client_operation_name.as_deref(),
                            kind: client_operation_kind,
                        },
                        jwt: client_jwt.clone(),
                        path_params: client_path_params.clone(),
                    }.into(),
                    introspection_context: opts.introspection_context.clone(),
                    operation_type_name: opts.operation_type_name.clone(),
                    operation_kind: opts.operation_kind.clone(),
                    executors: opts.executors.clone(),
                    jwt_auth_forwarding: opts.jwt_auth_forwarding.clone(),
                    initial_errors,
                    span: GraphQLOperationSpan { span: opts.span.clone() },
                    // TODO: plugins for subscriptions are not yet supported
                    plugin_req_state: None,
                    graphql_error_recorder: None,
                    operation_name_factory: operation_name_factory.clone(),
                    demand_control_context: opts.demand_control_context.clone(),
                    response_header_sink: response_header_sink.clone(),
                    error_masking_runtime: opts.error_masking_runtime.clone(),
                    connection_fingerprint: opts.connection_fingerprint,
                    defer: None,
                    // entity fetches of a subscription never use the cache
                    response_cache: None,
                };
                match execute_query_plan_with_data(response.data, opts).await {
                    Ok(result) => yield result.body,
                    Err(ref err) => {
                        // fatal error, stream it and stop
                        log_plan_execution_error(err);
                        yield serialize_masked_failure(err.into(), error_masking_runtime.as_ref());
                        return;
                    }
                }
            }
        });

        return Ok(QueryPlanExecutionResult::Stream(PlanSubscriptionOutput {
            body: body_stream,
            error_count: 0, // NOTE: errors can only happen before streaming started
        }));
    }

    // query or mutation

    if let Some(defer) = opts.defer.take() {
        let (mut body, error_count) = execute_deferred(opts, defer);
        // runs until the primary part is out, the response's head comes from it
        let head = match body.next().await {
            Some(DeferredItem::Head(head)) => head,
            // the stream gives its head first, or nothing when it stopped before it
            Some(DeferredItem::Part(body)) => PartsHead {
                body,
                ..Default::default()
            },
            None => PartsHead::default(),
        };
        let rest = body
            .filter_map(|item| {
                std::future::ready(match item {
                    DeferredItem::Part(part) => Some(part),
                    DeferredItem::Head(_) => None,
                })
            })
            .boxed();
        return Ok(QueryPlanExecutionResult::Parts(PlanPartsOutput {
            head,
            rest,
            error_count,
        }));
    }

    let introspection_context_clone = Arc::clone(&opts.introspection_context);
    // An operation without fields, like `{ topProducts @skip(if: true) { name } }`,
    // still has `{}` as its data.
    let data = if let Some(introspection_query) = &introspection_context_clone.query {
        resolve_introspection(introspection_query, &introspection_context_clone)
    } else {
        Value::Object(Vec::new())
    };

    execute_query_plan_with_data(data, opts)
        .await
        .map(QueryPlanExecutionResult::Single)
}

/// The error the deferred parts end with when the request timed out, the same one a request
/// that times out before its response gets.
fn timeout_error() -> GraphQLError {
    let error = crate::pipeline::error::PipelineError::from(
        crate::pipeline::error::ClientPipelineError::TimeoutError,
    );
    GraphQLError::from_message_and_code(error.graphql_error_message(), error.graphql_error_code())
}

/// A projected part, or the masked error that goes out in its place as the stream's last part.
fn part_or_failure<T>(
    part: Result<T, ProjectionError>,
    error_masking_runtime: &Option<ErrorMaskingRuntime>,
) -> Result<T, Vec<u8>> {
    part.map_err(|err| serialize_masked_failure(failure_error(err), error_masking_runtime))
}

/// The error a part that couldn't be written goes out with, logged.
fn failure_error(err: ProjectionError) -> GraphQLError {
    let err = PlanExecutionError::new(
        PlanExecutionErrorKind::ProjectionFailure(err),
        LazyPlanContext {
            subgraph_name: || None,
            affected_path: || None,
        },
    );
    log_plan_execution_error(&err);
    (&err).into()
}

/// An end callback a plugin's `on_execute` left.
type OnExecuteEndCallback<'exec> =
    Box<dyn FnOnce(OnExecuteEndHookPayload<'exec>) -> OnExecuteEndHookResult<'exec> + Send + 'exec>;

/// Runs every plugin's `on_execute`, in order. Gives back the payload as the last one left it
/// and the end callbacks they registered, or the response a plugin answered with.
async fn run_start_hooks<'exec>(
    plugins: &'exec [RouterPluginBoxed],
    mut payload: OnExecuteStartHookPayload<'exec>,
) -> Result<
    (
        OnExecuteStartHookPayload<'exec>,
        Vec<OnExecuteEndCallback<'exec>>,
    ),
    // boxed, a whole response, and the rare way out
    Box<OnExecuteResponse>,
> {
    let mut on_end_callbacks = Vec::new();
    for plugin in plugins {
        let result = plugin.on_execute(payload).await;
        payload = result.payload;
        match result.control_flow {
            StartControlFlow::Proceed => {}
            StartControlFlow::EndWithResponse(response) => return Err(Box::new(response)),
            StartControlFlow::OnEnd(callback) => on_end_callbacks.push(callback),
        }
    }
    Ok((payload, on_end_callbacks))
}

/// Runs the end callbacks, in order. Gives back the payload as the last one left it, or the
/// response one answered with, along with the payload's headers.
fn run_end_hooks<'exec>(
    callbacks: Vec<OnExecuteEndCallback<'exec>>,
    mut payload: OnExecuteEndHookPayload<'exec>,
) -> Result<OnExecuteEndHookPayload<'exec>, Box<(OnExecuteResponse, ResponseHeaderAggregator)>> {
    for callback in callbacks {
        let result = callback(payload);
        payload = result.payload;
        if let EndControlFlow::EndWithResponse(response) = result.control_flow {
            return Err(Box::new((response, payload.response_headers)));
        }
    }
    Ok(payload)
}

/// The actual cost of `data`. Over the limit is only logged, the subgraphs answered already.
fn actual_cost(
    demand_control: &DemandControlExecutionContext,
    data: &Value<'_>,
    variables: &Option<HashMap<String, sonic_rs::Value>>,
    subgraph_response_cost_tracker: &SubgraphResponseCostTracker<'_>,
    operation_name: Option<&str>,
) -> u64 {
    let actual =
        demand_control.calculate_actual_cost(data, variables, subgraph_response_cost_tracker);
    if actual > demand_control.operation.operation_max_cost {
        warn!(
            target: targets::DEMAND_CONTROL,
            operation_name = ?operation_name,
            actual_cost = actual,
            estimated_cost = demand_control.evaluation.estimated_cost,
            max_cost = demand_control.operation.operation_max_cost,
            "actual cost exceeds max cost (not enforced)"
        );
    }
    actual
}

/// The response a plugin answered with.
fn on_execute_output(
    response: OnExecuteResponse,
    response_header_sink: &ResponseHeaderSink,
) -> PlanExecutionOutput {
    match response {
        OnExecuteResponse::Output(response) => response,
        OnExecuteResponse::EarlyResponse(response) => {
            early_http_response_into_execution_output(response, response_header_sink)
        }
    }
}

/// Puts `errors` on the operation's span and in the error metrics. `total` is the span's count,
/// it's set, not added to.
fn record_errors(
    span: &GraphQLOperationSpan,
    recorder: Option<&GraphQLErrorMetricsRecorder>,
    errors: &[GraphQLError],
    total: usize,
) {
    if errors.is_empty() {
        return;
    }
    span.record_error_count(total);
    span.record_errors(|| errors.iter().map(|e| e.into()).collect());
    if let Some(recorder) = recorder {
        recorder.record_errors(|| errors.iter().map(|err| err.extensions.code.as_deref()));
    }
}

/// Errors as the client gets them: through the plugins' `on_graphql_error`, which can also pick
/// the status, then masked.
fn errors_for_client(
    plugin_state: Option<&PluginRequestState<'_>>,
    error_masking_runtime: Option<&ErrorMaskingRuntime>,
    mut errors: Vec<GraphQLError>,
) -> (Vec<GraphQLError>, StatusCode) {
    let mut status_code = StatusCode::OK;
    if let Some(state) = plugin_state.filter(|_| !errors.is_empty()) {
        (errors, status_code) = handle_graphql_errors_with_plugins(
            state.plugins.as_ref(),
            state.context.as_ref(),
            &state.request_context,
            errors,
            status_code,
        );
    }
    if let Some(runtime) = error_masking_runtime {
        errors.iter_mut().for_each(|error| runtime.apply(error));
    }
    (errors, status_code)
}

/// The subgraph extensions gathered so far, leaving none.
fn take_extensions(ctx: &mut ExecutionContext<'_>) -> HashMap<String, sonic_rs::Value> {
    let mut extensions = HashMap::new();
    std::mem::take(&mut ctx.extensions_aggregator).merge_into(&mut extensions);
    extensions
}

/// A query or mutation with an active `@defer`. Everything runs inside the returned stream:
/// fetches start as soon as their inputs are in, and each part goes out once all its data is.
/// The stream owns all it needs, it keeps going after the request handler returns.
///
/// Plugins get a copy of the request, rebuilt inside the stream. `on_execute` starts as usual,
/// its end callbacks run once before the primary part (`has_next: true`), and `on_graphql_error`
/// runs for every part.
fn execute_deferred(
    opts: QueryPlanExecutionOpts<'_>,
    defer: DeferExecution,
) -> (BoxStream<'static, DeferredItem>, Arc<AtomicUsize>) {
    // every field by name, so a new one has to be handled here: the stream outlives `opts`
    let QueryPlanExecutionOpts {
        query_plan: _,
        operation_for_plan,
        projection_plan,
        headers_plan,
        extensions_plan,
        variable_values,
        extensions,
        client_request,
        introspection_context,
        operation_type_name,
        operation_kind,
        executors,
        jwt_auth_forwarding,
        graphql_error_recorder,
        demand_control_context,
        initial_errors,
        span,
        plugin_req_state,
        operation_name_factory,
        response_header_sink,
        error_masking_runtime,
        connection_fingerprint,
        defer: _,
        response_cache,
    } = opts;
    let method = client_request.method.clone();
    let url = client_request.url.clone();
    let headers = client_request.headers.clone();
    let operation_name = client_request.operation.name.map(|s| s.to_string());
    let operation_query = client_request.operation.query.to_string();
    let operation_kind_str = client_request.operation.kind;
    let jwt = client_request.jwt.clone();
    let path_params = client_request.path_params.clone().into_owned();
    let expose_query_plan = extensions.query_plan.is_some();
    let mut extensions_map = extensions.extensions;
    let variables = variable_values.variables_map.clone();
    // the plugin state borrows the request, the stream gets its own copy of what it needs
    let owned_plugin_state = plugin_req_state.as_ref().map(OwnedPluginRequestState::from);
    let error_count = Arc::new(AtomicUsize::new(0));
    let error_count_out = error_count.clone();

    let operation_span = span.span.clone();
    let mut body = Box::pin(async_stream::stream! {
        let client_request = ClientRequestDetails {
            method: &method,
            url: &url,
            headers,
            operation: OperationDetails {
                query: &operation_query,
                name: operation_name.as_deref(),
                kind: operation_kind_str,
            },
            jwt,
            path_params,
        };
        let plugin_state = owned_plugin_state.as_ref().map(OwnedPluginRequestState::borrow);
        // fetches use the cache like any query's. No CDN labels or debug header: the response
        // is `no-store` and its headers go out before the deferred fetches answer
        let request_cache = response_cache
            .as_ref()
            .and_then(|cache| cache.for_request(&client_request, &operation_kind));
        // when a plugin answers for us, its answer is the only part
        let answered_by_plugin = |output: PlanExecutionOutput| {
            error_count.fetch_add(output.error_count, Ordering::Relaxed);
            DeferredItem::Head(PartsHead {
                body: output.body,
                status: output.status_code,
                plugin_response: true,
            })
        };
        let aliased_requests = AliasedRequests::default();
        let executor = Executor {
            variable_values: &variables,
            schema_metadata: &introspection_context.metadata,
            executors: &executors,
            client_request: &client_request,
            headers_plan: &headers_plan,
            extensions_plan: &extensions_plan,
            jwt_forwarding_plan: jwt_auth_forwarding,
            dedupe_subgraph_requests: operation_kind.is_query(),
            demand_control_context: demand_control_context.clone(),
            plugin_req_state: plugin_state.as_ref(),
            operation_name_factory: &operation_name_factory,
            connection_fingerprint,
            aliased_requests: &aliased_requests,
            // the projection plan leaves the deferred fields out, a field that's still coming
            // can't make `data` null
            mutation_stop: operation_kind.is_mutation().then(|| MutationStop {
                projection_plan: &projection_plan,
                operation_type_name: operation_type_name.as_str(),
            }),
            response_cache: request_cache.as_ref(),
        };
        let mut data = match &introspection_context.query {
            Some(query) => resolve_introspection(query, &introspection_context),
            None => Value::Object(Vec::new()),
        };
        let mut initial_errors = initial_errors;

        let mut on_end_callbacks = vec![];
        if let Some(plugin_state) = plugin_state.as_ref() {
            let start_payload = OnExecuteStartHookPayload {
                router_http_request: &plugin_state.router_http_request,
                context: &plugin_state.context,
                request_context: plugin_state.request_context.for_plugin::<hooks::OnExecute>(),
                query_plan: &defer.query_plan,
                operation_for_plan: &operation_for_plan,
                data,
                errors: initial_errors,
                extensions: extensions_map,
                variable_values: &variables,
                dedupe_subgraph_requests: operation_kind.is_query(),
                demand_control_estimate: demand_control_context.as_ref().map(|dc| {
                    DemandControlEstimatedCost {
                        estimated: dc.evaluation.estimated_cost,
                        max: dc.operation.operation_max_cost,
                    }
                }),
            };
            let start_payload = match run_start_hooks(&plugin_state.plugins, start_payload).await {
                Ok((start_payload, callbacks)) => {
                    on_end_callbacks = callbacks;
                    start_payload
                }
                Err(response) => {
                    let output = on_execute_output(*response, &response_header_sink);
                    yield answered_by_plugin(output);
                    return;
                }
            };
            data = start_payload.data;
            initial_errors = start_payload.errors;
            extensions_map = start_payload.extensions;
        }

        let mut exec_ctx = ExecutionContext::new(data, initial_errors);
        // a part's errors as the client gets them: through `on_graphql_error`, which runs for
        // every part, then masked. The status it picks only counts for the primary part, the
        // response head goes out with it
        let for_client = |errors: Vec<GraphQLError>| {
            errors_for_client(plugin_state.as_ref(), error_masking_runtime.as_ref().as_ref(), errors)
        };
        // the span gets the total of all parts so far
        let record_errors = |errors: &[GraphQLError]| {
            let total = error_count.fetch_add(errors.len(), Ordering::Relaxed) + errors.len();
            record_errors(&span, graphql_error_recorder.as_ref(), errors, total);
        };
        // the cost of everything that came in, for the telemetry, once the response is done
        let report_cost = |exec_ctx: &ExecutionContext| {
            if let Some(demand_control) = executor.demand_control_context.as_ref() {
                let actual = actual_cost(
                    demand_control,
                    &exec_ctx.data,
                    &variables,
                    &exec_ctx.subgraph_response_cost_tracker,
                    operation_name.as_deref(),
                );
                demand_control.report_telemetry(actual, operation_name.as_deref(), &span);
            }
        };

        let mut run = FetchRun::new(&defer.query_plan);
        // the deferred part each fetch is for, to tell when a part is ready
        let fills: SmallVec<[Option<DeferId>; 16]> =
            run.fetches().iter().map(|node| part_of_fetch(node)).collect();
        let mut writer = IncrementalWriter::new(
            &defer.plans,
            &projection_plan,
            &introspection_context.metadata,
            &variables,
            defer.format,
            &defer.layout.parts,
        );

        // fetches run like any plan's, the primary part goes out once its own are done
        loop {
            run.start(&executor, &mut exec_ctx);
            if fills.iter().zip(run.done()).all(|(fills, done)| fills.is_some() || *done) {
                break;
            }
            run.advance(&executor, &mut exec_ctx).await;
        }

        let (errors, origins) = run.take_errors(&mut exec_ctx);
        record_errors(&errors);
        // errors from deferred fetches are their fragments'. Like the ones that come after the
        // primary part, they skip the end hooks, which only get the primary part's
        let (errors, deferred_errors): (Vec<_>, Vec<_>) = errors
            .into_iter()
            .zip(origins)
            .partition(|(_, origin)| origin.is_none());
        let mut errors: Vec<GraphQLError> = errors.into_iter().map(|(error, _)| error).collect();
        let mut demand_control_cost = None;
        let mut primary_cost = 0;
        if let Some(demand_control) = executor.demand_control_context.as_ref() {
            // what came in so far, the limit is checked once everything did, at the end
            let actual = demand_control.calculate_actual_cost(
                &exec_ctx.data,
                &variables,
                &exec_ctx.subgraph_response_cost_tracker,
            );
            demand_control_cost = Some(DemandControlCost {
                estimated: demand_control.evaluation.estimated_cost,
                max: demand_control.operation.operation_max_cost,
                actual,
            });
            primary_cost = actual;
            // headers go out with the primary part, telemetry gets the cost of every part at the end
            demand_control.apply_expose_headers(&mut exec_ctx.response_headers_aggregator, actual);
        }
        // the policy goes out before the deferred fetches answer, and theirs could be stricter
        // or missing. So the whole response is `no-store`, whatever the subgraphs sent
        cache_control::forbid(&mut exec_ctx.response_headers_aggregator);
        // stored after the end hooks, so what they set goes out with the primary part
        let mut response_headers = std::mem::take(&mut exec_ctx.response_headers_aggregator);
        let display_plan = expose_query_plan.then(|| defer.display_plan());
        let mut extensions = ExecutionResultExtensions {
            query_plan: display_plan.as_ref(),
            extensions: extensions_map,
        };
        std::mem::take(&mut exec_ctx.extensions_aggregator).merge_into(&mut extensions.extensions);
        let mut size_estimate = exec_ctx.response_storage.estimate_final_response_size();

        // end hooks run once, before the primary part, `has_next` tells them more is coming.
        // what they change in `data` shows in the later parts too.
        if let Some(state) = plugin_state.as_ref().filter(|_| !on_end_callbacks.is_empty()) {
            let end_payload = OnExecuteEndHookPayload {
                data: std::mem::take(&mut exec_ctx.data),
                errors,
                extensions: std::mem::take(&mut extensions.extensions),
                response_size_estimate: size_estimate,
                request_context: state.request_context.for_plugin::<hooks::OnExecute>(),
                demand_control_cost,
                response_headers,
                has_next: true,
            };
            let end_payload = match run_end_hooks(on_end_callbacks, end_payload) {
                Ok(end_payload) => end_payload,
                Err(early) => {
                    // the fetches ran, same as the regular path counts them
                    if let Some(demand_control) = executor.demand_control_context.as_ref() {
                        demand_control.report_telemetry(primary_cost, operation_name.as_deref(), &span);
                    }
                    let (response, headers) = *early;
                    response_header_sink.store(headers);
                    let output = on_execute_output(response, &response_header_sink);
                    yield answered_by_plugin(output);
                    return;
                }
            };
            exec_ctx.data = end_payload.data;
            errors = end_payload.errors;
            extensions.extensions = end_payload.extensions;
            size_estimate = end_payload.response_size_estimate;
            response_headers = end_payload.response_headers;
            // hooks can't loosen the cache policy
            cache_control::forbid(&mut response_headers);
        }
        // the handler reads these once the primary part is out
        response_header_sink.store(response_headers);

        // only the primary part's own errors count for the status, the writer tells them apart
        let mut status_code = StatusCode::OK;
        let mut origins = vec![None; errors.len()];
        for (error, origin) in deferred_errors {
            errors.push(error);
            origins.push(origin);
        }
        let primary = writer.primary(
            &exec_ctx.data,
            errors,
            origins,
            &extensions,
            &operation_type_name,
            size_estimate,
            |errors, own| {
                let (errors, status) = for_client(errors);
                if own {
                    status_code = status;
                }
                errors
            },
        );
        // an `only-if-cached` request the cache couldn't answer by the primary part
        if status_code == StatusCode::OK
            && request_cache
                .as_ref()
                .is_some_and(RequestCache::unsatisfied)
        {
            status_code = StatusCode::GATEWAY_TIMEOUT;
        }
        match part_or_failure(primary, &error_masking_runtime) {
            Ok(part) => {
                yield DeferredItem::Head(PartsHead {
                    body: part,
                    status: status_code,
                    plugin_response: false,
                });
            }
            Err(failure) => {
                report_cost(&exec_ctx);
                // like a regular response that fails, see `InternalPipelineError`
                yield DeferredItem::Head(PartsHead {
                    body: failure,
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    plugin_response: false,
                });
                return;
            }
        }

        // then each deferred fragment once its own fetches are done, no matter how its siblings
        // are doing. Once nothing is left to deliver, deferred fetches still running are dropped.
        // The request timeout covers these parts too, the handler is done once the primary part
        // is out
        let mut timeout = defer.deadline.map(|deadline| {
            futures_timer::Delay::new(deadline.saturating_duration_since(std::time::Instant::now()))
        });
        while writer.has_next() {
            // past the deadline nothing else starts or goes out, even when the client only reads
            // on after it
            let past = defer
                .deadline
                .is_some_and(|deadline| std::time::Instant::now() >= deadline);
            if !past {
                run.start(&executor, &mut exec_ctx);
                // the parts with fetches still to finish, each once. Worked out here and not
                // for every fragment, there can be one per list item. Its own list too, the run
                // gives up its errors before the part is written
                let mut busy: SmallVec<[DeferId; 8]> = SmallVec::new();
                for (fills, done) in fills.iter().zip(run.done()) {
                    if let Some(id) = fills.filter(|id| !done && !busy.contains(id)) {
                        busy.push(id);
                    }
                }
                // a part that reads fields from a sibling waits for it, see
                // `DeferPart::reads_from`, which has the parts those read from too
                // ponytail: waits for all of the sibling's fetches, only the ones that bring the
                // shared field are needed. Narrow it if a fast part waiting on a slow one shows up
                let waiting: SmallVec<[DeferId; 8]> = defer
                    .layout
                    .parts
                    .iter()
                    .enumerate()
                    .map(|(index, part)| (DeferId::from_index(index), part))
                    .filter(|(id, part)| {
                        !busy.contains(id) && part.reads_from.iter().any(|from| busy.contains(from))
                    })
                    .map(|(id, _)| id)
                    .collect();
                busy.extend(waiting);
                // a fragment's part is its `@defer` at its path, any list index matching. A
                // fragment with no part, like one only on introspection fields, has no fetches
                let ready = |group: &DeferGroup, path: &[GraphQLErrorPathSegment]| {
                    let position = group.marker.position;
                    !busy.iter().any(|id| {
                        let part = &defer.layout.parts[id.index()];
                        part.position == position && is_part_path(&part.path, path)
                    })
                };
                if writer.has_ready(ready) {
                    // what the subgraphs sent since the last part goes with this one
                    writer.add_extensions(take_extensions(&mut exec_ctx));
                    let (errors, origins) = run.take_errors(&mut exec_ctx);
                    record_errors(&errors);
                    match writer.next(&exec_ctx.data, for_client(errors).0, origins, ready) {
                        Ok(Some(part)) => yield DeferredItem::Part(part),
                        Ok(None) => break,
                        Err(err) => {
                            // the announced fragments end with the failure, the stream with
                            // `hasNext: false`
                            let mut error = failure_error(err);
                            if let Some(runtime) = error_masking_runtime.as_ref() {
                                runtime.apply(&mut error);
                            }
                            let last = writer.fail_pending(Vec::new(), Vec::new(), error);
                            match part_or_failure(last, &error_masking_runtime) {
                                Ok(part) | Err(part) => yield DeferredItem::Part(part),
                            }
                            report_cost(&exec_ctx);
                            return;
                        }
                    }
                    continue;
                }
                // the timer is polled first, so when both are done the deadline wins
                let timed_out = match timeout.as_mut() {
                    Some(timeout) => matches!(
                        futures::future::select(
                            timeout,
                            std::pin::pin!(run.advance(&executor, &mut exec_ctx)),
                        )
                        .await,
                        futures::future::Either::Left(_)
                    ),
                    None => {
                        run.advance(&executor, &mut exec_ctx).await;
                        false
                    }
                };
                if !timed_out {
                    continue;
                }
            }
            // the fragments still pending end with the timeout error, what's still running is
            // dropped with the run
            writer.add_extensions(take_extensions(&mut exec_ctx));
            let (mut errors, origins) = run.take_errors(&mut exec_ctx);
            errors.push(timeout_error());
            record_errors(&errors);
            let (mut errors, _) = for_client(errors);
            let error = errors.pop().expect("one out for every one in");
            match part_or_failure(
                writer.fail_pending(errors, origins, error),
                &error_masking_runtime,
            ) {
                Ok(part) | Err(part) => yield DeferredItem::Part(part),
            }
            break;
        }

        report_cost(&exec_ctx);
    });
    // the parts after the primary one are read with the response body, after the handler
    // returned and outside its spans. So every poll goes into `graphql.operation` and
    // `graphql.execute`, the span we're called in. Without it the deferred fetches start traces
    // of their own, and both spans end with the primary part: a span ends at its last exit
    let execute_span = tracing::Span::current();
    let body = Box::pin(futures::stream::poll_fn(move |cx| {
        let _operation = operation_span.enter();
        let _execute = execute_span.enter();
        body.poll_next_unpin(cx)
    }));

    (body, error_count_out)
}

async fn execute_query_plan_with_data<'exec>(
    mut data: Value<'exec>,
    mut opts: QueryPlanExecutionOpts<'exec>,
) -> Result<PlanExecutionOutput, PlanExecutionError> {
    // declared first so they outlive everything that borrows from them
    let aliased_requests = AliasedRequests::default();
    let response_cache = opts.response_cache.clone();
    let client_request = Arc::clone(&opts.client_request);
    let request_cache = response_cache
        .as_ref()
        .and_then(|cache| cache.for_request(client_request.as_ref(), &opts.operation_kind));
    let mut errors = opts.initial_errors;

    let dedupe_subgraph_requests = opts.operation_kind.is_query();

    let mut on_end_callbacks = vec![];

    // TODO: coprocessor.on_execution_request
    if let Some(plugin_req_state) = opts.plugin_req_state.as_ref() {
        let start_payload = OnExecuteStartHookPayload {
            router_http_request: &plugin_req_state.router_http_request,
            context: &plugin_req_state.context,
            request_context: plugin_req_state
                .request_context
                .for_plugin::<hooks::OnExecute>(),
            query_plan: opts.query_plan,
            operation_for_plan: &opts.operation_for_plan,
            data,
            errors,
            extensions: opts.extensions.extensions,
            variable_values: &opts.variable_values.variables_map,
            dedupe_subgraph_requests,
            demand_control_estimate: opts.demand_control_context.as_ref().map(|dc| {
                DemandControlEstimatedCost {
                    estimated: dc.evaluation.estimated_cost,
                    max: dc.operation.operation_max_cost,
                }
            }),
        };

        let start_payload = match run_start_hooks(&plugin_req_state.plugins, start_payload).await {
            Ok((start_payload, callbacks)) => {
                on_end_callbacks = callbacks;
                start_payload
            }
            Err(response) => return Ok(on_execute_output(*response, &opts.response_header_sink)),
        };

        // Give the ownership back to variables
        data = start_payload.data;
        errors = start_payload.errors;
        opts.extensions.extensions = start_payload.extensions;
    }

    let mut exec_ctx = ExecutionContext::new(data, errors);
    exec_ctx.cdn_labels = request_cache.as_ref().and_then(RequestCache::cdn_labels);
    // No need for `new`, it has too many parameters
    // We can directly create `Executor` instance here
    let executor = Executor {
        variable_values: &opts.variable_values.variables_map,
        schema_metadata: &opts.introspection_context.metadata,
        executors: &opts.executors,
        client_request: &opts.client_request,
        headers_plan: &opts.headers_plan,
        extensions_plan: &opts.extensions_plan,
        jwt_forwarding_plan: opts.jwt_auth_forwarding,
        dedupe_subgraph_requests,
        demand_control_context: opts.demand_control_context.clone(),
        plugin_req_state: opts.plugin_req_state.as_ref(),
        operation_name_factory: &opts.operation_name_factory,
        connection_fingerprint: opts.connection_fingerprint,
        aliased_requests: &aliased_requests,
        mutation_stop: opts.operation_kind.is_mutation().then(|| MutationStop {
            projection_plan: &opts.projection_plan,
            operation_type_name: opts.operation_type_name.as_str(),
        }),
        response_cache: request_cache.as_ref(),
    };

    executor.execute_plan(&mut exec_ctx, opts.query_plan).await;

    let error_count = exec_ctx.errors.len(); // Added for usage reporting
    record_errors(
        &opts.span,
        opts.graphql_error_recorder.as_ref(),
        &exec_ctx.errors,
        error_count,
    );

    let mut data = exec_ctx.data;
    let mut errors = exec_ctx.errors;

    summary::record(|s| s.set_partial_response(error_count > 0 && !data.is_null()));
    let mut response_size_estimate = exec_ctx.response_storage.estimate_final_response_size();

    let mut demand_control_cost = None;
    if let Some(demand_control) = executor.demand_control_context {
        let actual = actual_cost(
            &demand_control,
            &data,
            &opts.variable_values.variables_map,
            &exec_ctx.subgraph_response_cost_tracker,
            opts.operation_for_plan.name.as_deref(),
        );

        demand_control_cost = Some(DemandControlCost {
            estimated: demand_control.evaluation.estimated_cost,
            max: demand_control.operation.operation_max_cost,
            actual,
        });

        demand_control.report_telemetry(
            actual,
            opts.operation_for_plan.name.as_deref(),
            &opts.span,
        );
        demand_control.apply_expose_headers(&mut exec_ctx.response_headers_aggregator, actual);
    }

    cache_control::finalize(
        &mut exec_ctx.response_headers_aggregator,
        // force no-store for mutations and errors (execution or graphql errors)
        opts.operation_kind.is_mutation() || !errors.is_empty(),
        // response_storage.len() counts subgraphs that returned bytes, which is
        // exactly what we need: a plugin hook can short-circuit with a bytes-less
        // SubgraphResponse, but in that case it also produces no cache-control header,
        // so both sides of the comparison in finalize stay in sync - that fetch is
        // invisible to both counters and cancels out (is safe to ignore)
        exec_ctx.response_storage.len(),
    );
    if let Some(request_cache) = &request_cache {
        request_cache.apply_headers(
            &mut exec_ctx.response_headers_aggregator,
            exec_ctx.cdn_labels.as_ref(),
        );
    }

    // stored into the sink only after the end callbacks, so plugin header writes
    // win over the merged cache-control and land in the shared (deduped) response
    let mut response_headers = std::mem::take(&mut exec_ctx.response_headers_aggregator);

    // merge_into takes ownership of the aggregator to drain it in one pass; mem::take
    // gives us ownership while leaving a default (empty) aggregator in place, since
    // exec_ctx is still borrowed and we cannot move out of it directly
    std::mem::take(&mut exec_ctx.extensions_aggregator).merge_into(&mut opts.extensions.extensions);

    // TODO: coprocessor.on_execution_response
    if !on_end_callbacks.is_empty() {
        let end_payload = OnExecuteEndHookPayload {
            data,
            errors,
            extensions: opts.extensions.extensions,
            response_size_estimate,
            request_context: opts
                .plugin_req_state
                .as_ref()
                .map(|state| state.request_context.for_plugin::<hooks::OnExecute>())
                .expect("plugin state not available, but on_end_callbacks are present"),
            demand_control_cost,
            response_headers,
            has_next: false,
        };

        let end_payload = match run_end_hooks(on_end_callbacks, end_payload) {
            Ok(end_payload) => end_payload,
            Err(early) => {
                let (response, headers) = *early;
                // an early response's own headers replace these when it has any
                opts.response_header_sink.store(headers);
                return Ok(on_execute_output(response, &opts.response_header_sink));
            }
        };

        // Give the ownership back to variables
        data = end_payload.data;
        errors = end_payload.errors;
        opts.extensions.extensions = end_payload.extensions;
        response_size_estimate = end_payload.response_size_estimate;
        response_headers = end_payload.response_headers;

        // end hooks may have written a cacheable cache-control or added errors, so
        // re-apply the no-store rule on the final state. plugins can tighten the
        // policy, never loosen it for mutations or errored responses
        if opts.operation_kind.is_mutation() || !errors.is_empty() {
            cache_control::finalize(&mut response_headers, true, 0);
        }
    }

    opts.response_header_sink.store(response_headers);

    let (errors, mut status_code) = errors_for_client(
        opts.plugin_req_state.as_ref(),
        opts.error_masking_runtime.as_ref().as_ref(),
        errors,
    );
    // an `only-if-cached` request the cache couldn't fully answer
    if status_code == StatusCode::OK
        && request_cache
            .as_ref()
            .is_some_and(RequestCache::unsatisfied)
    {
        status_code = StatusCode::GATEWAY_TIMEOUT;
    }

    let body = project_by_operation(
        &data,
        errors,
        &opts.extensions,
        opts.operation_type_name.as_str(),
        &opts.projection_plan,
        &opts.variable_values.variables_map,
        response_size_estimate,
        &opts.introspection_context.metadata,
    )
    .with_plan_context(LazyPlanContext {
        subgraph_name: || None,
        affected_path: || None,
    })?;

    Ok(PlanExecutionOutput {
        body,
        error_count,
        status_code,
    })
}

pub struct Executor<'exec> {
    pub variable_values: &'exec Option<VariablesMap>,
    pub schema_metadata: &'exec SchemaMetadata,
    pub executors: &'exec SubgraphExecutorMap,
    pub client_request: &'exec ClientRequestDetails<'exec>,
    pub headers_plan: &'exec HeaderRulesPlan,
    pub extensions_plan: &'exec ExtensionsPlan,
    pub jwt_forwarding_plan: Option<Arc<JwtAuthForwardingPlan>>,
    pub dedupe_subgraph_requests: bool,
    pub demand_control_context: Option<Arc<DemandControlExecutionContext>>,
    pub plugin_req_state: Option<&'exec PluginRequestState<'exec>>,
    pub operation_name_factory: &'exec OperationNameFactory,
    pub connection_fingerprint: Option<ConnectionFingerprint>,
    pub aliased_requests: &'exec AliasedRequests,
    /// Set for a mutation, see `Executor::stops_mutation`.
    pub mutation_stop: Option<MutationStop<'exec>>,
    pub response_cache: Option<&'exec RequestCache<'exec>>,
}

/// What a mutation needs to tell whether `data` is `null` already, see
/// `Executor::stops_mutation`.
pub struct MutationStop<'exec> {
    pub projection_plan: &'exec ProjectionPlan,
    pub operation_type_name: &'exec str,
}

pub enum ExecutionJob<'exec> {
    Fetch {
        subgraph_name: &'exec str,
        operation: &'exec SubgraphFetchOperation,
        response: SubgraphResponse<'exec>,
        output_rewrites: Option<&'exec [FetchRewrite]>,
        // By default, this job is merged at the root. When this is set, we merge at
        // a specific path instead of the root (used for root re-entry fetches)
        merge_path: Option<ResponsePathRef<'exec>>,
        /// What the response cache needs from this job.
        cache: Option<JobCache<RootMiss>>,
    },
    FlattenFetch {
        subgraph_name: &'exec str,
        operation: &'exec SubgraphFetchOperation,
        response: SubgraphResponse<'exec>,
        flatten_node_path: &'exec FlattenNodePath,
        /// For each target, in walk order: which entity goes into it.
        target_entities: TargetEntities,
        /// Where each entity sits in this job's response.
        positions: EntityPositions,
        output_rewrites: Option<&'exec [FetchRewrite]>,
        /// What the response cache needs from this job.
        cache: Option<JobCache<EntityMiss>>,
    },
    BatchFetch {
        subgraph_name: &'exec str,
        operation: &'exec SubgraphFetchOperation,
        response: SubgraphResponse<'exec>,
        aliases: Vec<AliasBatchState<'exec>>,
        /// What the response cache needs from this job. A miss's keys and tags are in alias
        /// order, `entity_count` of each.
        cache: Option<JobCache<EntityMiss>>,
    },
    /// The jobs of one Flatten the response cache split into hits and misses.
    /// `process_job_result` unpacks it before anything else reads the job: the accessors below
    /// (`subgraph_name`, `response_ref` and the rest) hit `unreachable!` on a group. Unpack it
    /// first in any new place that takes jobs.
    Group(Vec<Result<ExecutionJob<'exec>, PlanExecutionError>>),
}

/// Where each entity of a Flatten sits in one job's `_entities` response.
pub enum EntityPositions {
    /// Where each context group's entities start, if the request sent the group.
    Offsets(Vec<Option<usize>>),
    /// Entity by entity. The response cache sends only some entities.
    Table(PositionTable),
}

/// In a [`PositionTable`], an entity that isn't in the response.
const NOT_SENT: u32 = u32::MAX;

/// Where each entity sits in a response, context group by context group, in one flat list.
pub struct PositionTable {
    /// Where each group's entities start in `positions`, plus the end.
    starts: Vec<u32>,
    /// `NOT_SENT` for an entity that isn't in the response.
    positions: Vec<u32>,
}

impl PositionTable {
    /// A table where only `group`, of `group_count`, has entities.
    fn only_group(group_count: usize, group: usize, positions: Vec<u32>) -> Self {
        let end = positions.len() as u32;
        Self {
            starts: (0..=group_count)
                .map(|start| if start <= group { 0 } else { end })
                .collect(),
            positions,
        }
    }

    fn group(&self, group: usize) -> &[u32] {
        match (self.starts.get(group), self.starts.get(group + 1)) {
            (Some(&start), Some(&end)) => &self.positions[start as usize..end as usize],
            _ => &[],
        }
    }

    #[inline]
    fn get(&self, group: usize, index: usize) -> Option<usize> {
        let position = *self.group(group).get(index)?;
        (position != NOT_SENT).then_some(position as usize)
    }

    /// Takes in the next wave's table, whose entities start at `offset`. Each wave has its own
    /// groups.
    fn absorb(&mut self, next: PositionTable, offset: usize) {
        let groups = self.starts.len().saturating_sub(1);
        let mut starts = Vec::with_capacity(groups + 1);
        let mut positions = Vec::with_capacity(self.positions.len() + next.positions.len());
        for group in 0..groups {
            starts.push(positions.len() as u32);
            positions.extend_from_slice(self.group(group));
            positions.extend(next.group(group).iter().map(|&position| {
                if position == NOT_SENT {
                    NOT_SENT
                } else {
                    position + offset as u32
                }
            }));
        }
        starts.push(positions.len() as u32);
        *self = Self { starts, positions };
    }
}

impl EntityPositions {
    /// Takes in the positions of the next wave of an aliased request, whose entities start at
    /// `offset`.
    fn absorb(&mut self, next: EntityPositions, offset: usize) {
        match (self, next) {
            (EntityPositions::Offsets(merged), EntityPositions::Offsets(next)) => {
                for (merged, next) in merged.iter_mut().zip(next) {
                    if let Some(next) = next {
                        *merged = Some(next + offset);
                    }
                }
            }
            (EntityPositions::Table(merged), EntityPositions::Table(next)) => {
                merged.absorb(next, offset)
            }
            _ => unreachable!("every wave of a batch is cached, or none is"),
        }
    }

    #[inline]
    fn get(&self, entity: Option<EntityRef>) -> Option<usize> {
        match self {
            EntityPositions::Offsets(offsets) => entity_index(entity, offsets),
            EntityPositions::Table(table) => {
                let EntityRef::Fetched {
                    context_group,
                    index,
                } = entity?
                else {
                    return None;
                };
                table.get(context_group as usize, index as usize)
            }
        }
    }
}

/// The representations of an entity fetch, alias by alias and context group by group, as one
/// flat list of slots. A Flatten is one alias.
#[derive(Clone)]
struct EntitySlots {
    /// Where each alias's groups start in `groups`, plus the end.
    aliases: Vec<u32>,
    /// Where each group's slots start, alias by alias, plus the end.
    groups: Vec<u32>,
}

impl EntitySlots {
    fn new<'a, 'g: 'a>(aliases: impl IntoIterator<Item = &'a [ContextGroup<'g>]>) -> Self {
        Self::from_counts(aliases.into_iter().map(|groups| {
            groups
                .iter()
                .map(|group| group.spans.len())
                .collect::<SmallVec<[usize; 4]>>()
        }))
    }

    fn from_counts<C: AsRef<[usize]>>(aliases: impl IntoIterator<Item = C>) -> Self {
        let mut alias_starts = vec![0];
        let mut group_starts = vec![0];
        for counts in aliases {
            for count in counts.as_ref() {
                group_starts.push(group_starts[group_starts.len() - 1] + *count as u32);
            }
            alias_starts.push(group_starts.len() as u32 - 1);
        }
        Self {
            aliases: alias_starts,
            groups: group_starts,
        }
    }

    fn len(&self) -> usize {
        self.groups.last().copied().unwrap_or_default() as usize
    }

    fn group_count(&self, alias: usize) -> usize {
        (self.aliases[alias + 1] - self.aliases[alias]) as usize
    }

    /// The slots of `alias`'s groups in `groups`. Groups past its last one are empty.
    fn range(&self, alias: usize, groups: std::ops::Range<usize>) -> std::ops::Range<usize> {
        let first = self.aliases[alias] as usize;
        let count = self.group_count(alias);
        let at = |group: usize| self.groups[first + group.min(count)] as usize;
        at(groups.start)..at(groups.end)
    }

    fn alias_range(&self, alias: usize) -> std::ops::Range<usize> {
        self.range(alias, 0..usize::MAX)
    }

    /// The slot of an entity, if `alias` has it.
    fn slot(&self, alias: usize, group: usize, index: usize) -> Option<usize> {
        let range = self.range(alias, group..group + 1);
        (group < self.group_count(alias) && index < range.len()).then_some(range.start + index)
    }

    /// `alias`'s positions as a table, from slot-indexed `positions`.
    fn table(&self, alias: usize, positions: &[u32]) -> PositionTable {
        let first = self.aliases[alias] as usize;
        let starts = &self.groups[first..=first + self.group_count(alias)];
        PositionTable {
            starts: starts.iter().map(|start| start - starts[0]).collect(),
            positions: positions[self.alias_range(alias)].to_vec(),
        }
    }
}

/// What one alias of an entity fetch is keyed by: the operation it sends unbatched, its
/// client variables, and its context groups.
struct KeyedAlias<'a, 'exec> {
    operation_digest: &'a OperationDigest,
    variable_usages: Option<&'exec BTreeSet<String>>,
    groups: &'a [ContextGroup<'exec>],
}

/// The misses of an entity fetch after its cache lookup.
struct EntityMisses {
    /// Each miss's key and tags, in slot order.
    keys: Vec<Option<CacheKeyPair>>,
    tags: Vec<Result<Vec<Tag>, UnmatchedTags>>,
    /// Where each alias's and group's misses start in `keys`.
    slots: EntitySlots,
    /// Each slot's index among its group's misses, `NOT_SENT` for a hit.
    positions: Vec<u32>,
}

impl EntityMisses {
    /// Moves out the keys and tags of `alias`'s misses in `groups`. Each goes out once.
    fn take(&mut self, alias: usize, groups: std::ops::Range<usize>, into: &mut EntityMiss) {
        let range = self.slots.range(alias, groups);
        into.keys
            .extend(self.keys[range.clone()].iter_mut().map(std::mem::take));
        into.tags.extend(
            self.tags[range]
                .iter_mut()
                .map(|tags| std::mem::replace(tags, Ok(Vec::new()))),
        );
    }
}

/// One subgraph request of a Flatten or BatchFetch, ready to be sent. `merge` is what its
/// response gets merged with: the representation indexes of a Flatten, the alias states of a
/// BatchFetch.
struct PreparedRequest<'exec, M> {
    operation: &'exec SubgraphFetchOperation,
    variables: Vec<(&'exec str, Vec<u8>)>,
    custom_scalar_paths: Option<&'exec CustomScalarPaths>,
    merge: M,
    /// Set when several groups went in one aliased request
    unalias: Option<Unalias<'exec>>,
}

/// Turns an aliased response back into the response of the original operation.
struct Unalias<'exec> {
    template: &'exec ContextAliasTemplate,
    groups: usize,
    /// Representations sent per response key of `template` and group
    counts: Vec<Vec<usize>>,
}

impl<'exec> Unalias<'exec> {
    fn apply(&self, response: &mut SubgraphResponse<'exec>) {
        unalias_response(response, self.template, self.groups, |key, group| {
            self.counts[key][group]
        });
    }
}

/// Each alias's context groups, and the entities of each of its paths.
type BatchGroups<'exec> = Vec<(Vec<ContextGroup<'exec>>, Vec<TargetEntities>)>;

/// One wave of a BatchFetch: the context group index it sends, its variables, and what each
/// alias sends in it.
struct BatchWave<'exec> {
    wave: usize,
    variables: Vec<(&'exec str, Vec<u8>)>,
    aliases: Vec<AliasBatchState<'exec>>,
}

/// One request of a BatchFetch: every alias's state, and which of the waves handed to
/// [`Executor::prepare_batch_requests`] it carries, by position.
type BatchMerge<'exec> = (Vec<AliasBatchState<'exec>>, std::ops::Range<usize>);

pub struct AliasBatchState<'exec> {
    alias_spec: &'exec EntityBatchAlias,
    /// How many representations we sent for this alias.
    entity_count: usize,
    /// Where each entity sits in the alias's response.
    positions: EntityPositions,
    paths: Vec<AliasPathState<'exec>>,
}

struct AliasPathState<'exec> {
    merge_path: ResponsePathRef<'exec>,
    target_entities: TargetEntities,
}

/// Where an entity sits in an `_entities` response that carries the context groups in
/// `context_group_offsets`.
#[inline]
fn entity_index(
    entity: Option<EntityRef>,
    context_group_offsets: &[Option<usize>],
) -> Option<usize> {
    let EntityRef::Fetched {
        context_group,
        index,
    } = entity?
    else {
        return None;
    };
    Some((*context_group_offsets.get(context_group as usize)?)? + index as usize)
}

/// Aliases that share a representations variable send one list, so they must send the same
/// misses: an entity counts as a hit only when every alias sharing its variable hit it.
/// `hits` is by slot, `variables` by alias.
fn keep_shared_lists_equal<T>(hits: &mut [Option<T>], slots: &EntitySlots, variables: &[&str]) {
    for (first, variable) in variables.iter().enumerate() {
        let sharing: SmallVec<[usize; 4]> = (first..variables.len())
            .filter(|alias| variables[*alias] == *variable)
            .collect();
        // each set of sharers is handled once, from its first alias
        if sharing.len() < 2 || variables[..first].contains(variable) {
            continue;
        }
        for group in 0..slots.group_count(first) {
            for index in 0..slots.range(first, group..group + 1).len() {
                let all_hit = sharing.iter().all(|alias| {
                    slots
                        .slot(*alias, group, index)
                        .is_some_and(|slot| hits[slot].is_some())
                });
                if !all_hit {
                    for alias in &sharing {
                        if let Some(slot) = slots.slot(*alias, group, index) {
                            hits[slot] = None;
                        }
                    }
                }
            }
        }
    }
}

/// Where each hit sits in its alias's list of the hit response, by slot, and each alias's hits.
fn hit_positions<'e>(
    hits: &'e [Option<Arc<crate::response_cache::store::CachedEntry>>],
    slots: &EntitySlots,
) -> (
    Vec<u32>,
    SmallVec<[Vec<&'e crate::response_cache::store::CachedEntry>; 4]>,
) {
    let mut positions = vec![NOT_SENT; hits.len()];
    let mut lists = SmallVec::new();
    for alias in 0..slots.aliases.len() - 1 {
        let mut list = Vec::new();
        for slot in slots.alias_range(alias) {
            if let Some(entry) = &hits[slot] {
                positions[slot] = list.len() as u32;
                list.push(entry.as_ref());
            }
        }
        lists.push(list);
    }
    (positions, lists)
}

/// Each entity's cache tags into the CDN header, or a mark that some couldn't be built.
fn add_entity_cache_tags(
    labels: &mut crate::response_cache::cdn::CdnLabels<'_>,
    tags: &[Result<Vec<Tag>, UnmatchedTags>],
) {
    for tags in tags {
        match tags {
            Ok(tags) => labels.add_cache_tags(cache_tag_strings(tags)),
            Err(_) => labels.mark_incomplete(),
        }
    }
}

/// What the CDN header needs from the hits.
fn hit_labels(
    keys: &[Option<CacheKeyPair>],
    hits: &[Option<Arc<crate::response_cache::store::CachedEntry>>],
) -> HitLabels {
    HitLabels::new(
        keys.iter()
            .zip(hits)
            .filter_map(|(key, hit)| hit.as_ref().and(key.as_ref())),
        hits.iter().flatten().map(Arc::as_ref),
    )
}

/// Offsets for a request that only carries `context_group`. All `None` when it's out of range.
fn single_context_group_offsets(
    context_group: usize,
    context_group_count: usize,
) -> Vec<Option<usize>> {
    (0..context_group_count)
        .map(|group| (group == context_group).then_some(0))
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct AliasIndex(usize);

#[derive(Default)]
struct BatchFetchErrors {
    by_alias_index: AHashMap<AliasIndex, Vec<GraphQLError>>,
    unmatched: Vec<GraphQLError>,
}

impl<'exec> ExecutionJob<'exec> {
    fn response(self) -> SubgraphResponse<'exec> {
        match self {
            ExecutionJob::Fetch { response, .. } => response,
            ExecutionJob::FlattenFetch { response, .. } => response,
            ExecutionJob::BatchFetch { response, .. } => response,
            ExecutionJob::Group(_) => unreachable!("a group is unpacked before use"),
        }
    }

    pub fn response_ref(&self) -> &SubgraphResponse<'exec> {
        match self {
            ExecutionJob::Fetch { response, .. } => response,
            ExecutionJob::FlattenFetch { response, .. } => response,
            ExecutionJob::BatchFetch { response, .. } => response,
            ExecutionJob::Group(_) => unreachable!("a group is unpacked before use"),
        }
    }

    fn response_mut(&mut self) -> &mut SubgraphResponse<'exec> {
        match self {
            ExecutionJob::Fetch { response, .. } => response,
            ExecutionJob::FlattenFetch { response, .. } => response,
            ExecutionJob::BatchFetch { response, .. } => response,
            ExecutionJob::Group(_) => unreachable!("a group is unpacked before use"),
        }
    }

    pub fn subgraph_name(&self) -> &'exec str {
        match self {
            ExecutionJob::Fetch { subgraph_name, .. } => subgraph_name,
            ExecutionJob::FlattenFetch { subgraph_name, .. } => subgraph_name,
            ExecutionJob::BatchFetch { subgraph_name, .. } => subgraph_name,
            ExecutionJob::Group(_) => unreachable!("a group is unpacked before use"),
        }
    }

    pub fn operation(&self) -> &'exec SubgraphFetchOperation {
        match self {
            ExecutionJob::Fetch { operation, .. } => operation,
            ExecutionJob::FlattenFetch { operation, .. } => operation,
            ExecutionJob::BatchFetch { operation, .. } => operation,
            ExecutionJob::Group(_) => unreachable!("a group is unpacked before use"),
        }
    }

    fn affected_path(&self) -> Option<ResponsePathRef<'exec>> {
        match self {
            ExecutionJob::Fetch { merge_path, .. } => *merge_path,
            ExecutionJob::FlattenFetch {
                flatten_node_path, ..
            } => Some(flatten_node_path.as_ref()),
            ExecutionJob::BatchFetch { .. } | ExecutionJob::Group(_) => None,
        }
    }

    /// For a cache miss, whether its subgraph request identified a user, and the fetch's
    /// cache plans.
    fn cache_miss(&self) -> Option<(bool, &Arc<FetchCachePlans>)> {
        match self {
            ExecutionJob::Fetch {
                cache: Some(JobCache::Miss(miss)),
                ..
            } => Some((miss.had_credentials, &miss.plans)),
            ExecutionJob::FlattenFetch {
                cache: Some(JobCache::Miss(miss)),
                ..
            }
            | ExecutionJob::BatchFetch {
                cache: Some(JobCache::Miss(miss)),
                ..
            } => Some((miss.had_credentials, &miss.plans)),
            _ => None,
        }
    }
}

/// The response cache for one fetch, when it's on for the subgraph.
#[derive(Clone, Copy)]
struct FetchCache<'exec> {
    request: &'exec RequestCache<'exec>,
    policy: &'exec SubgraphPolicy,
    schema_hash: &'exec [u8; 32],
}

struct PrepareExecutionJobOpts<'exec> {
    // The name of the subgraph
    subgraph_name: &'exec str,
    // Variable usages
    variable_usages: Option<&'exec BTreeSet<String>>,
    // Operation name
    operation_name: Option<String>,
    // Operation Kind
    operation_kind: Option<&'exec OperationKind>,
    // Operation
    operation: &'exec SubgraphFetchOperation,
    // Output rewrites
    output_rewrites: Option<&'exec [FetchRewrite]>,
    // Response paths whose values should stay raw JSON in `data`
    custom_scalar_paths: Option<&'exec CustomScalarPaths>,
    // If the fetch job is for a flatten node, we pass the filtered representations,
    raw_variable_values: Option<Vec<(&'exec str, Vec<u8>)>>,
    // and the path to the representations in the original response for error handling and normalization
    affected_path: Option<ResponsePathRef<'exec>>,
    // The subgraph request headers, when the response cache already built them for its key
    headers: Option<HeaderMap>,
}

type JobResult<'exec> = Result<ExecutionJob<'exec>, PlanExecutionError>;

/// One run of a plan's fetches. Each starts as soon as the fetches it waits for are done (the
/// plan's schedule says which), results are merged as they come in, and every fetch that's done
/// lets go of the ones waiting for it.
struct FetchRun<'exec, 'wave> {
    fetches: SmallVec<[&'exec PlanNode; 16]>,
    schedule: &'exec PlanSchedule,
    /// How many fetches each one still waits for.
    waits: SmallVec<[u32; 16]>,
    /// How many jobs each running fetch has left.
    jobs_left: SmallVec<[u32; 16]>,
    done: SmallVec<[bool; 16]>,
    /// Fetches that don't wait for anything anymore and haven't started.
    ready: SmallVec<[u32; 16]>,
    /// Jobs with the fetch they're for.
    running: FuturesUnordered<Join<Ready<u32>, BoxFuture<'wave, JobResult<'exec>>>>,
    /// Something failed, so nothing is copied anymore, see [`Executor::copy_into`]. Kept here
    /// because errors of a part that went out are gone from the context.
    failed: bool,
    /// The part of the fetch each error in the context came from, see [`Self::take_errors`].
    /// Filled once there's an error, a fetch with none never touches it.
    origins: Vec<Option<DeferId>>,
    /// For the mutation fields each fetch runs, see [`Executor::stops_mutation`].
    plan: &'exec QueryPlan,
    /// The mutation fields that ran.
    done_fields: Vec<&'exec str>,
    /// A mutation field made `data` null, nothing else runs.
    stopped: bool,
}

impl<'exec> Executor<'exec> {
    /// A mutation runs its fields one after another, and stops once the ones that ran make the
    /// response's `data` `null`: a `null`, from an error or missing, that reaches the root through
    /// non-null fields. A GraphQL server running the operation on its own doesn't run the fields
    /// after that either. Checked before each fetch that runs mutation fields, the ones before it
    /// are done by then. Only after an error, a subgraph doesn't leave out a non-null field
    /// without one.
    fn stops_mutation(
        &self,
        ctx: &ExecutionContext<'exec>,
        plan: &QueryPlan,
        index: usize,
        done_fields: &[&str],
    ) -> bool {
        let Some(stop) = &self.mutation_stop else {
            return false;
        };
        if ctx.errors.is_empty() || done_fields.is_empty() || plan.mutation_fields(index).is_none()
        {
            return false;
        }
        // a projection error fails the response later anyway, with a better message
        let stops = done_root_fields_null_data(
            &ctx.data,
            done_fields,
            stop.operation_type_name,
            stop.projection_plan,
            self.variable_values,
            self.schema_metadata,
        )
        .unwrap_or(false);
        if stops {
            debug!(
                target: targets::GRAPHQL_EXECUTION,
                "a mutation field made `data` null, the fields after it don't run",
            );
        }
        stops
    }
}

impl<'exec, 'wave> FetchRun<'exec, 'wave> {
    fn new(plan: &'exec QueryPlan) -> Self {
        let fetches = plan.node().map(plan_fetches).unwrap_or_default();
        let schedule = plan.schedule();
        debug_assert_eq!(
            fetches.len(),
            schedule.fetch_count(),
            "the schedule is for these nodes"
        );
        let waits = SmallVec::from_slice(schedule.waits());
        let ready = (0..fetches.len() as u32)
            .filter(|index| waits[*index as usize] == 0)
            .collect();
        Self {
            jobs_left: smallvec![0; fetches.len()],
            done: smallvec![false; fetches.len()],
            fetches,
            schedule,
            waits,
            ready,
            running: FuturesUnordered::new(),
            failed: false,
            origins: Vec::new(),
            plan,
            done_fields: Vec::new(),
            stopped: false,
        }
    }

    /// The fetches, in the order the schedule counts them.
    fn fetches(&self) -> &[&'exec PlanNode] {
        &self.fetches
    }

    /// Which fetches are done, by position.
    fn done(&self) -> &[bool] {
        &self.done
    }

    /// Starts every fetch that's ready. Primary ones first, then in the plan's order: with
    /// `@defer` the client is waiting for the primary part. `ctx.data` is only borrowed to
    /// prepare the jobs, they run without it.
    fn start(&mut self, executor: &'wave Executor<'exec>, ctx: &mut ExecutionContext<'exec>) {
        let fetches = &self.fetches;
        self.ready.sort_unstable_by_key(|index| {
            Reverse((part_of_fetch(fetches[*index as usize]).is_some(), *index))
        });
        while let Some(index) = self.ready.pop() {
            if self.stopped
                || executor.stops_mutation(ctx, self.plan, index as usize, &self.done_fields)
            {
                // nothing runs once `data` is `null`, the fetches only let go of each other
                self.stopped = true;
                self.finish(index);
                continue;
            }
            let mut copies = Vec::new();
            let copy_into = executor
                .copy_into(ctx, &mut copies)
                .filter(|_| !self.failed);
            let jobs =
                executor.prepare_job_future(self.fetches[index as usize], &ctx.data, copy_into);
            // in before anything waiting for this fetch is prepared, a fetch that copied
            // everything has no jobs and lets them go right away
            entity_reuse::merge_copies(&mut ctx.data, copies, executor.schema_metadata);
            if jobs.is_empty() {
                self.finish(index);
                continue;
            }
            self.jobs_left[index as usize] = jobs.len() as u32;
            self.running
                .extend(jobs.into_iter().map(|job| join(ready(index), job)));
        }
    }

    /// Merges the next job that's done. `false` when nothing is running.
    async fn next(
        &mut self,
        executor: &'wave Executor<'exec>,
        ctx: &mut ExecutionContext<'exec>,
    ) -> bool {
        let Some((index, result)) = self.running.next().await else {
            return false;
        };
        let before = ctx.errors.len();
        executor.process_job_result(ctx, result);
        if ctx.errors.len() > before {
            // the errors came from this fetch, with `@defer` they're its part's
            let part = part_of_fetch(self.fetches[index as usize]);
            self.origins.resize(before, None);
            self.origins.resize(ctx.errors.len(), part);
        }
        self.failed |= !ctx.errors.is_empty();
        self.jobs_left[index as usize] -= 1;
        if self.jobs_left[index as usize] == 0 {
            // a fetch turned off by `@include`/`@skip` has no jobs and never gets here, its
            // fields didn't run
            self.done_fields.extend(
                self.plan
                    .mutation_fields(index as usize)
                    .unwrap_or_default()
                    .iter()
                    .map(String::as_str),
            );
            self.finish(index);
        }
        true
    }

    /// Takes the errors so far out of the context, with the part of the fetch each came from:
    /// `None` for the primary part's fetches and for errors from before the run.
    fn take_errors(
        &mut self,
        ctx: &mut ExecutionContext<'exec>,
    ) -> (Vec<GraphQLError>, Vec<Option<DeferId>>) {
        let errors = std::mem::take(&mut ctx.errors);
        let mut origins = std::mem::take(&mut self.origins);
        origins.resize(errors.len(), None);
        (errors, origins)
    }

    /// The `index`th fetch is done: the fetches waiting only for it are ready.
    fn finish(&mut self, index: u32) {
        self.done[index as usize] = true;
        for &dependent in self.schedule.dependents(index as usize) {
            self.waits[dependent as usize] -= 1;
            if self.waits[dependent as usize] == 0 {
                self.ready.push(dependent);
            }
        }
    }

    /// Logs fetches that never ran. The schedule has no cycles, so once nothing is running every
    /// fetch was let go and ran, or had nothing to run. One still waiting means the schedule
    /// doesn't fit the plan, a bug.
    fn check_finished(&self) {
        if self.waits.iter().any(|&waits| waits != 0) {
            error!(
                target: targets::GRAPHQL_EXECUTION,
                waits = ?self.waits,
                "fetches still waiting after the plan finished",
            );
        }
    }

    /// [`Self::next`], for a run that's read while it goes. When nothing is running and nothing
    /// could start, which can't happen with a well-formed schedule, every fetch counts as done,
    /// so nothing waits on them forever.
    async fn advance(
        &mut self,
        executor: &'wave Executor<'exec>,
        ctx: &mut ExecutionContext<'exec>,
    ) {
        if !self.next(executor, ctx).await {
            self.check_finished();
            self.done.fill(true);
        }
    }
}

impl<'exec> Executor<'exec> {
    /// Runs the fetches of the plan, see [`FetchRun`].
    async fn execute_plan(&self, ctx: &mut ExecutionContext<'exec>, plan: &'exec QueryPlan) {
        let mut run = FetchRun::new(plan);
        loop {
            run.start(self, ctx);
            if !run.next(self, ctx).await {
                break;
            }
        }
        run.check_finished();
    }

    /// Where copies of entities already in the response go, `None` when we can't copy. Once
    /// anything failed, a value in the response might be a `null` from an error, so we stop
    /// copying from it and ask the subgraphs.
    fn copy_into<'c>(
        &self,
        ctx: &ExecutionContext<'exec>,
        copies: &'c mut Vec<Copies<'exec, 'exec>>,
    ) -> Option<&'c mut Vec<Copies<'exec, 'exec>>> {
        (self.executors.entity_reuse_enabled() && ctx.errors.is_empty()).then_some(copies)
    }

    fn prepare_root_reentry_fetch_job<'wave>(
        &'wave self,
        flatten_node: &'exec FlattenNode,
        fetch_node: &'exec FetchNode,
    ) -> BoxFuture<'wave, Result<ExecutionJob<'exec>, PlanExecutionError>> {
        self.prepare_execution_job(PrepareExecutionJobOpts {
            subgraph_name: &fetch_node.service_name,
            variable_usages: fetch_node.variable_usages.as_ref(),
            operation_name: self
                .operation_name_factory
                .generate(&fetch_node.service_name, fetch_node.id),
            operation_kind: fetch_node.operation_kind.as_ref(),
            operation: &fetch_node.operation,
            output_rewrites: fetch_node.output_rewrites.as_deref(),
            custom_scalar_paths: fetch_node.custom_scalar_paths.as_ref(),
            raw_variable_values: None,
            affected_path: Some(flatten_node.path.as_ref()),
            headers: None,
        })
        .boxed()
    }

    /// Splits the waves of a BatchFetch into subgraph requests. When the operation allows it,
    /// several waves go in one aliased request, the rest are sent one by one.
    fn prepare_batch_requests(
        &self,
        batch_fetch_node: &'exec BatchFetchNode,
        waves: Vec<BatchWave<'exec>>,
    ) -> Vec<PreparedRequest<'exec, BatchMerge<'exec>>> {
        let waves_per_request = batch_fetch_node.operation.max_context_groups();
        let mut requests = Vec::new();
        let mut waves = waves.into_iter().peekable();
        let mut next_wave = 0;
        while waves.peek().is_some() {
            let chunk: Vec<_> = waves.by_ref().take(waves_per_request).collect();
            let first_wave = next_wave;
            next_wave += chunk.len();
            let template = if chunk.len() < 2 {
                None
            } else {
                batch_fetch_node.operation.context_alias_template()
            };
            let Some(template) = template else {
                requests.extend(chunk.into_iter().enumerate().map(|(index, wave)| {
                    PreparedRequest {
                        operation: &batch_fetch_node.operation,
                        variables: wave.variables,
                        custom_scalar_paths: batch_fetch_node.custom_scalar_paths.as_ref(),
                        merge: (wave.aliases, first_wave + index..first_wave + index + 1),
                        unalias: None,
                    }
                }));
                continue;
            };
            let wave_count = chunk.len();
            // the aliases of the first wave take in the entities of all the others
            let mut chunk = chunk.into_iter();
            let Some(BatchWave {
                variables: values,
                aliases: mut merged_aliases,
                ..
            }) = chunk.next()
            else {
                continue;
            };
            let mut values_per_wave = Vec::with_capacity(wave_count);
            values_per_wave.push(values);
            // representations sent per alias and wave
            let mut counts: Vec<Vec<usize>> = Vec::with_capacity(merged_aliases.len());
            // representations sent per alias so far, so where the next wave starts
            let mut offsets: Vec<usize> = Vec::with_capacity(merged_aliases.len());
            for alias in &merged_aliases {
                counts.push(vec![alias.entity_count]);
                offsets.push(alias.entity_count);
            }
            for BatchWave {
                variables: values,
                aliases,
                ..
            } in chunk
            {
                values_per_wave.push(values);
                for (((merged, counts), offset), alias) in merged_aliases
                    .iter_mut()
                    .zip(&mut counts)
                    .zip(&mut offsets)
                    .zip(aliases)
                {
                    let count = alias.entity_count;
                    counts.push(count);
                    merged.positions.absorb(alias.positions, *offset);
                    merged.entity_count += count;
                    *offset += count;
                }
            }
            let (operation, variables) = self.aliased_requests.write(template, values_per_wave);
            // the batch alias behind every response key, looked up once
            let batch_aliases = &batch_fetch_node.entity_batch.aliases;
            let counts = template
                .response_keys
                .iter()
                .map(|key| {
                    batch_aliases
                        .iter()
                        .position(|alias| alias.alias == *key)
                        .map_or_else(
                            || vec![0; wave_count],
                            |alias| std::mem::take(&mut counts[alias]),
                        )
                })
                .collect();
            requests.push(PreparedRequest {
                operation,
                variables,
                custom_scalar_paths: template.custom_scalar_paths(),
                merge: (merged_aliases, first_wave..next_wave),
                unalias: Some(Unalias {
                    template,
                    groups: wave_count,
                    counts,
                }),
            });
        }

        requests
    }

    /// Splits the context groups of a Flatten into subgraph requests, like
    /// [`Self::prepare_batch_requests`] does with waves.
    fn prepare_flatten_requests(
        &self,
        fetch_node: &'exec FetchNode,
        groups: Vec<ContextGroup<'exec>>,
    ) -> Vec<PreparedRequest<'exec, Vec<Option<usize>>>> {
        let groups_per_request = fetch_node.operation.max_context_groups();
        let group_count = groups.len();
        let mut requests = Vec::new();
        let mut groups = groups
            .into_iter()
            .enumerate()
            .filter(|(_, group)| group.count > 0)
            .peekable();
        while groups.peek().is_some() {
            let chunk: Vec<_> = groups.by_ref().take(groups_per_request).collect();
            let template = if chunk.len() < 2 {
                None
            } else {
                fetch_node.operation.context_alias_template()
            };
            let Some(template) = template else {
                requests.extend(chunk.into_iter().map(|(group_index, group)| {
                    let mut variables = group.variables;
                    variables.push(("representations", group.representations));
                    PreparedRequest {
                        operation: &fetch_node.operation,
                        variables,
                        custom_scalar_paths: fetch_node.custom_scalar_paths.as_ref(),
                        merge: single_context_group_offsets(group_index, group_count),
                        unalias: None,
                    }
                }));
                continue;
            };
            let mut values_per_group = Vec::with_capacity(chunk.len());
            let mut context_group_offsets = vec![None; group_count];
            // representations sent per group
            let mut counts = Vec::with_capacity(chunk.len());
            let mut offset = 0;
            for (group_index, group) in chunk {
                let count = group.count;
                counts.push(count);
                context_group_offsets[group_index] = Some(offset);
                offset += count;
                let mut values = group.variables;
                values.push(("representations", group.representations));
                values_per_group.push(values);
            }
            let (operation, variables) = self.aliased_requests.write(template, values_per_group);
            requests.push(PreparedRequest {
                operation,
                variables,
                custom_scalar_paths: template.custom_scalar_paths(),
                merge: context_group_offsets,
                unalias: Some(Unalias {
                    template,
                    groups: counts.len(),
                    // every response key sent the same representations
                    counts: vec![counts; template.response_keys.len()],
                }),
            });
        }

        requests
    }

    /// Whether a fetch or batch alias runs, see `FetchNode::run_if`. A variable counts when it's
    /// `true`.
    fn runs(&self, run_if: Option<&[ConditionGroup]>) -> bool {
        run_if.is_none_or(|groups| {
            groups.iter().any(|group| {
                group.holds(|name| {
                    self.variable_values
                        .as_ref()
                        .and_then(|vars| vars.get(name))
                        .is_some_and(|value| matches!(value.as_ref(), ValueRef::Bool(true)))
                })
            })
        })
    }

    /**
     * This function is sync, because we only need the immutable borrow of `ctx.data` to prepare the subgraph request,
     * and the actual execution of the subgraph request is done in `prepare_fetch_job` which is async.
     * So we do everything in sync with `ctx.data` and return futures for the actual execution of the subgraph requests.
     *
     * A node can produce no futures (a flatten node with no data) or many (one per chunk of
     * groups of contextual argument values, see `ContextAliasTemplate`).
     */
    fn prepare_job_future<'wave>(
        &'wave self,
        node: &'exec PlanNode,
        data: &Value<'exec>,
        copy_into: Option<&mut Vec<Copies<'exec, 'exec>>>,
    ) -> Vec<BoxFuture<'wave, Result<ExecutionJob<'exec>, PlanExecutionError>>> {
        match node {
            PlanNode::Fetch(fetch_node) if !self.runs(fetch_node.run_if.as_deref()) => Vec::new(),
            PlanNode::Fetch(fetch_node) => {
                let opts = PrepareExecutionJobOpts {
                    subgraph_name: &fetch_node.service_name,
                    variable_usages: fetch_node.variable_usages.as_ref(),
                    operation_name: self
                        .operation_name_factory
                        .generate(&fetch_node.service_name, fetch_node.id),
                    operation_kind: fetch_node.operation_kind.as_ref(),
                    operation: &fetch_node.operation,
                    output_rewrites: fetch_node.output_rewrites.as_deref(),
                    custom_scalar_paths: fetch_node.custom_scalar_paths.as_ref(),
                    raw_variable_values: None,
                    affected_path: None,
                    headers: None,
                };
                match self.cache_for(&fetch_node.service_name) {
                    Some(cache) => vec![self
                        .prepare_cached_fetch_job(
                            cache,
                            fetch_node.response_cache.get(&fetch_node.operation),
                            opts,
                        )
                        .boxed()],
                    None => vec![self.prepare_execution_job(opts).boxed()],
                }
            }
            PlanNode::BatchFetch(batch_fetch_node) => {
                let cache = self.cache_for(&batch_fetch_node.service_name);
                let groups = self.collect_batch_groups(
                    &batch_fetch_node.entity_batch,
                    data,
                    self.schema_metadata
                        .entity_keys
                        .of_subgraph(&batch_fetch_node.service_name),
                    copy_into,
                    cache.is_some(),
                );
                let has_entities = || {
                    groups
                        .iter()
                        .any(|(groups, _)| groups.iter().any(|group| group.count > 0))
                };
                // keys come from the fetches the aliases were merged from. A plan made by
                // hand may not have them, and isn't cached.
                let unbatched = || -> Option<Vec<&UnbatchedFetch>> {
                    batch_fetch_node
                        .entity_batch
                        .aliases
                        .iter()
                        .map(|alias| alias.unbatched.as_deref())
                        .collect()
                };
                if let Some(cache) = cache.filter(|_| has_entities()) {
                    if let Some(unbatched) = unbatched() {
                        return vec![self
                            .prepare_cached_batch_job(cache, batch_fetch_node, unbatched, groups)
                            .boxed()];
                    }
                }
                let waves = Self::batch_waves(&batch_fetch_node.entity_batch, groups, None);

                if waves.is_empty() {
                    // All alias lists are empty, so nothing to fetch.
                    // We skip the network call to save time.
                    debug!(
                        target: targets::GRAPHQL_EXECUTION,
                        alias_count = batch_fetch_node.entity_batch.aliases.len(),
                        "Skipping batched entity fetch with no representations"
                    );
                }

                self.prepare_batch_requests(batch_fetch_node, waves)
                    .into_iter()
                    .map(|request| self.batch_request_job(batch_fetch_node, request, None))
                    .collect()
            }
            PlanNode::Flatten(flatten_node) => {
                let fetch_node = match flatten_node.node.as_ref() {
                    PlanNode::Fetch(fetch_node) => fetch_node,
                    _ => return Vec::new(),
                };
                if !self.runs(fetch_node.run_if.as_deref()) {
                    return Vec::new();
                }

                // If there are no requirements in the node (no _entities call), then we only need to make
                // a regular call. This happens when we perform subgraph re-entry.
                // So we can just create the fetch step future with the info we have
                let Some(requires_nodes) = fetch_node.requires.as_ref() else {
                    return vec![self.prepare_root_reentry_fetch_job(flatten_node, fetch_node)];
                };

                let cache = self.cache_for(&fetch_node.service_name);
                let Collected {
                    groups,
                    mut targets,
                    copies,
                } = collect_context_entities(
                    data,
                    [flatten_node.path.as_ref()],
                    requires_nodes,
                    fetch_node.input_rewrites.as_deref(),
                    &fetch_node.context,
                    &self.schema_metadata.possible_types,
                    self.schema_metadata
                        .entity_keys
                        .of_subgraph(&fetch_node.service_name),
                    fetch_node
                        .entity_reuse
                        .as_deref()
                        .filter(|_| copy_into.is_some()),
                    cache.is_some(),
                );
                let target_entities = targets.pop().unwrap_or_default();
                if let Some(copy_into) = copy_into.filter(|_| !copies.is_empty()) {
                    copy_into.push(Copies {
                        paths: vec![(flatten_node.path.as_ref(), Arc::clone(&target_entities))],
                        copies,
                    });
                }

                if let Some(cache) = cache.filter(|_| groups.iter().any(|group| group.count > 0)) {
                    return vec![self
                        .prepare_cached_flatten_job(
                            cache,
                            flatten_node,
                            fetch_node,
                            groups,
                            target_entities,
                        )
                        .boxed()];
                }

                self.prepare_flatten_requests(fetch_node, groups)
                    .into_iter()
                    .map(|mut request| {
                        let positions =
                            EntityPositions::Offsets(std::mem::take(&mut request.merge));
                        self.flatten_request_job(
                            flatten_node,
                            fetch_node,
                            request,
                            Arc::clone(&target_entities),
                            positions,
                            None,
                        )
                    })
                    .collect()
            }
            // Our Query Planner does not produce any other plan node types in ParallelNode
            _ => Vec::new(),
        }
    }

    // We handle `Result` instead of passing `PlanExecutionError` directly
    // as PipelineError so the first occurrence of an error does not stop the whole execution
    // But those errors are added to the final GraphQL response in `errors` field
    // of the GraphQL response
    // For example, if a subgraph is down, the rest of the plan can still be executed
    // See `error_handling_e2e_tests` for reproduction
    fn process_job_result(
        &self,
        ctx: &mut ExecutionContext<'exec>,
        job: Result<ExecutionJob<'exec>, PlanExecutionError>,
    ) {
        match job {
            Ok(ExecutionJob::Group(jobs)) => {
                for job in jobs {
                    self.process_job_result(ctx, job);
                }
            }
            Err(ref err) => {
                if let (Some(subgraph_name), Some(subgraph_headers)) = (
                    err.subgraph_name().as_deref(),
                    err.subgraph_response_headers(),
                ) {
                    if let Err(ref propagation_err) = apply_subgraph_response_headers(
                        self.headers_plan,
                        subgraph_name,
                        subgraph_headers,
                        self.client_request,
                        &mut ctx.response_headers_aggregator,
                    )
                    .with_plan_context(LazyPlanContext {
                        subgraph_name: || Some(subgraph_name.to_string()),
                        affected_path: || err.affected_path().clone(),
                    }) {
                        self.log_error(propagation_err);
                        ctx.errors.push(propagation_err.into());
                    }
                }

                self.log_error(err);
                ctx.errors.push(err.into());
            }
            Ok(mut job) => {
                let subgraph_name = job.subgraph_name();
                let affected_path = job.affected_path();

                // decided before the response headers reach the client header merge
                let miss = job
                    .cache_miss()
                    .map(|(had_credentials, plans)| (had_credentials, Arc::clone(plans)));
                let mut fetch_hints = None;
                let decision = match (self.response_cache, &miss) {
                    (Some(cache), Some((had_credentials, plans))) => {
                        let had_credentials = *had_credentials;
                        fetch_hints =
                            cache.fetch_hints(plans, job.operation(), self.schema_metadata);
                        let (hints, entries) = match &job {
                            ExecutionJob::FlattenFetch {
                                cache: Some(JobCache::Miss(miss)),
                                ..
                            }
                            | ExecutionJob::BatchFetch {
                                cache: Some(JobCache::Miss(miss)),
                                ..
                            } => (
                                cache.entity_hints(fetch_hints, &miss.keys),
                                miss.keys.iter().flatten().count(),
                            ),
                            _ => (RequestCache::root_hints(fetch_hints), 1),
                        };
                        Some(cache.decide(
                            subgraph_name,
                            had_credentials,
                            job.response_ref(),
                            hints,
                            entries,
                        ))
                    }
                    _ => None,
                };
                if let Some(labels) = ctx.cdn_labels.as_mut() {
                    labels.add_subgraph(subgraph_name);
                    match &mut job {
                        ExecutionJob::Fetch {
                            cache: Some(JobCache::Hit(hit)),
                            ..
                        }
                        | ExecutionJob::FlattenFetch {
                            cache: Some(JobCache::Hit(hit)),
                            ..
                        }
                        | ExecutionJob::BatchFetch {
                            cache: Some(JobCache::Hit(hit)),
                            ..
                        } => {
                            for type_name in &hit.type_names {
                                labels.add_type(subgraph_name, type_name);
                            }
                            labels.add_cache_tags(std::mem::take(&mut hit.cache_tags));
                        }
                        ExecutionJob::Fetch {
                            cache: Some(JobCache::Miss(miss)),
                            ..
                        } => labels.add_type(subgraph_name, &miss.key.type_name),
                        ExecutionJob::FlattenFetch {
                            cache: Some(JobCache::Miss(miss)),
                            ..
                        }
                        | ExecutionJob::BatchFetch {
                            cache: Some(JobCache::Miss(miss)),
                            ..
                        } => {
                            for key in miss.keys.iter().flatten() {
                                labels.add_type(subgraph_name, &key.type_name);
                            }
                        }
                        // a fetch that skipped the cache adds only its subgraph. Nothing else
                        // can purge it, and its own Cache-Control decides if the CDN keeps it
                        _ => {}
                    }
                }

                if let Some(value) = decision.as_ref().and_then(|d| d.client_header.clone()) {
                    let response = job.response_mut();
                    let mut headers = response.headers.as_deref().cloned().unwrap_or_default();
                    headers.insert(http::header::CACHE_CONTROL, value);
                    response.headers = Some(Arc::new(headers));
                }

                if let Some(demand_control) = &self.demand_control_context {
                    demand_control.record_subgraph_response_cost(
                        &mut ctx.subgraph_response_cost_tracker,
                        &job,
                        self.variable_values,
                    );
                }

                if let Some(ref subgraph_headers) = job.response_ref().headers {
                    if let Err(ref err) = apply_subgraph_response_headers(
                        self.headers_plan,
                        job.subgraph_name(),
                        subgraph_headers,
                        self.client_request,
                        &mut ctx.response_headers_aggregator,
                    )
                    .with_plan_context(LazyPlanContext {
                        subgraph_name: || Some(subgraph_name.to_string()),
                        affected_path: || affected_path.map(|p| p.to_string()),
                    }) {
                        self.log_error(err);
                        ctx.errors.push(err.into());
                    }
                }

                if let Some(ref subgraph_extensions) = job.response_ref().extensions {
                    apply_subgraph_extensions(
                        self.extensions_plan,
                        subgraph_extensions,
                        &mut ctx.extensions_aggregator,
                    );
                }

                match job {
                    ExecutionJob::Fetch {
                        mut response,
                        output_rewrites,
                        merge_path,
                        cache,
                        operation,
                        ..
                    } => {
                        if let (Some(request_cache), Some(JobCache::Miss(miss)), Some(decision)) =
                            (self.response_cache, &cache, &decision)
                        {
                            // a miss the router doesn't store can still be stored by a CDN,
                            // so its tags are built for the CDN header all the same
                            if request_cache.will_store(decision) || ctx.cdn_labels.is_some() {
                                let tags = request_cache.root_entry_tags(
                                    subgraph_name,
                                    miss,
                                    self.root_tags(
                                        subgraph_name,
                                        request_cache.indexes(subgraph_name),
                                        &miss.plans,
                                        operation,
                                        &response,
                                    ),
                                );
                                if let Some(labels) = ctx.cdn_labels.as_mut() {
                                    match &tags {
                                        Ok(tags) => labels.add_cache_tags(cache_tag_strings(tags)),
                                        Err(_) => labels.mark_incomplete(),
                                    }
                                }
                                request_cache.store_root(
                                    subgraph_name,
                                    miss,
                                    decision,
                                    fetch_hints,
                                    &response,
                                    tags,
                                );
                            }
                        }
                        if let Some(response_bytes) = response.bytes {
                            ctx.response_storage.add_response(response_bytes);
                        }
                        if let Some(output_rewrites) = output_rewrites {
                            for output_rewrite in output_rewrites {
                                output_rewrite.rewrite(
                                    &self.schema_metadata.possible_types,
                                    &mut response.data,
                                );
                            }
                        }

                        match merge_path {
                            // Root fetch
                            None => deep_merge(&mut ctx.data, response.data),
                            // Root re-entry
                            Some(merge_path) => {
                                let source = response.data;
                                traverse_and_callback_mut(
                                    &mut ctx.data,
                                    merge_path.as_slice(),
                                    self.schema_metadata,
                                    None,
                                    &mut |target, _error_path| {
                                        deep_merge_from(target, &source);
                                    },
                                );
                            }
                        }

                        ctx.handle_errors(subgraph_name, affected_path, response.errors, None);
                    }
                    ExecutionJob::FlattenFetch {
                        mut response,
                        flatten_node_path,
                        ref target_entities,
                        ref positions,
                        output_rewrites,
                        cache,
                        ..
                    } => {
                        if let Some(response_bytes) = response.bytes {
                            ctx.response_storage.add_response(response_bytes);
                        }
                        if let Some(mut entities) = response.data.take_entities() {
                            if let (
                                Some(request_cache),
                                Some(JobCache::Miss(mut miss)),
                                Some(decision),
                            ) = (self.response_cache, cache, &decision)
                            {
                                let tags = std::mem::take(&mut miss.tags);
                                if let Some(labels) = ctx.cdn_labels.as_mut() {
                                    add_entity_cache_tags(labels, &tags);
                                }
                                request_cache.store_entities(
                                    subgraph_name,
                                    &miss.keys,
                                    decision,
                                    fetch_hints,
                                    response.errors.as_deref(),
                                    &entities,
                                    tags,
                                );
                            }
                            if let Some(output_rewrites) = output_rewrites {
                                for output_rewrite in output_rewrites {
                                    for entity in &mut entities {
                                        output_rewrite
                                            .rewrite(&self.schema_metadata.possible_types, entity);
                                    }
                                }
                            }

                            let mut index = 0;
                            let normalized_path = flatten_node_path.as_slice();
                            // If there is an error in the response, then collect the paths for normalizing the error
                            let initial_error_path = response.errors.as_ref().map(|_| {
                                GraphQLErrorPath::with_capacity(normalized_path.len() + 2)
                            });
                            let mut entity_index_error_map = response
                                .errors
                                .as_ref()
                                .map(|_| HashMap::with_capacity(entities.len()));
                            let mut merger = EntityMerger::new(
                                &mut entities,
                                target_entities
                                    .iter()
                                    .filter_map(|entity| positions.get(*entity)),
                            );
                            traverse_and_callback_mut(
                                &mut ctx.data,
                                normalized_path,
                                self.schema_metadata,
                                initial_error_path,
                                &mut |target, error_path| {
                                    let entity = target_entities.get(index).copied().flatten();
                                    index += 1;

                                    if let Some(entity_index) = positions.get(entity) {
                                        if let (Some(error_path), Some(entity_index_error_map)) =
                                            (error_path, entity_index_error_map.as_mut())
                                        {
                                            let error_paths = entity_index_error_map
                                                .entry(entity_index)
                                                .or_insert_with(Vec::new);
                                            error_paths.push(error_path);
                                        }
                                        merger.merge_into(target, entity_index);
                                    }
                                },
                            );

                            ctx.handle_errors(
                                subgraph_name,
                                affected_path,
                                response.errors,
                                entity_index_error_map,
                            );
                        } else {
                            ctx.handle_errors(subgraph_name, affected_path, response.errors, None);
                        }
                    }
                    ExecutionJob::BatchFetch {
                        mut response,
                        aliases,
                        cache,
                        ..
                    } => {
                        if let Some(response_bytes) = response.bytes {
                            ctx.response_storage.add_response(response_bytes);
                        }

                        // Split errors by alias
                        let mut errors =
                            self.partition_batch_errors_by_alias(&aliases, response.errors.take());
                        // Take returned entities per alias
                        let mut entities_by_alias =
                            Self::collect_batched_entities_by_alias(&mut response.data, &aliases);

                        if let (
                            Some(request_cache),
                            Some(JobCache::Miss(mut miss)),
                            Some(decision),
                        ) = (self.response_cache, cache, &decision)
                        {
                            let mut tags = std::mem::take(&mut miss.tags).into_iter();
                            if let Some(labels) = ctx.cdn_labels.as_mut() {
                                add_entity_cache_tags(labels, tags.as_slice());
                            }
                            // an error that points to no alias could be about any entity
                            if errors.unmatched.is_empty() {
                                let mut keys = miss.keys.as_slice();
                                for (alias_index, alias_state) in aliases.iter().enumerate() {
                                    let count = alias_state.entity_count.min(keys.len());
                                    let (alias_keys, rest) = keys.split_at(count);
                                    keys = rest;
                                    let alias_tags: Vec<_> = tags.by_ref().take(count).collect();
                                    let alias_index = AliasIndex(alias_index);
                                    let Some(entities) = entities_by_alias.get(&alias_index) else {
                                        continue;
                                    };
                                    if count > 0 {
                                        request_cache.store_entities(
                                            subgraph_name,
                                            alias_keys,
                                            decision,
                                            fetch_hints,
                                            errors
                                                .by_alias_index
                                                .get(&alias_index)
                                                .map(Vec::as_slice),
                                            entities,
                                            alias_tags,
                                        );
                                    }
                                }
                            }
                        }

                        for (alias_index, alias_state) in aliases.iter().enumerate() {
                            let alias_index = AliasIndex(alias_index);
                            let mut alias_errors = errors.by_alias_index.remove(&alias_index);
                            // Merge entities back into execution context (final data)
                            // and attach alias errors and unmatched errors
                            let entity_index_error_map = self.merge_batch_alias_entities(
                                ctx,
                                alias_state,
                                entities_by_alias.get_mut(&alias_index),
                                alias_errors.as_deref(),
                            );

                            let affected_path = if alias_state.paths.len() == 1 {
                                Some(alias_state.paths[0].merge_path)
                            } else {
                                None
                            };

                            // Attach alias errors
                            ctx.handle_errors(
                                subgraph_name,
                                affected_path,
                                alias_errors.take(),
                                entity_index_error_map,
                            );
                        }

                        // Attach errors that do not point to any known alias.
                        if !errors.unmatched.is_empty() {
                            ctx.handle_errors(subgraph_name, None, Some(errors.unmatched), None);
                        }

                        tracing::trace!(
                            target: targets::GRAPHQL_EXECUTION,
                            alias_count = aliases.len(),
                            "Patched entity batch alias results"
                        );
                    }
                    ExecutionJob::Group(_) => unreachable!("a group is unpacked above"),
                }
            }
        }
    }

    fn log_error(&self, error: &PlanExecutionError) {
        log_plan_execution_error(error);
    }

    fn partition_batch_errors_by_alias(
        &self,
        aliases: &[AliasBatchState<'exec>],
        response_errors: Option<Vec<GraphQLError>>,
    ) -> BatchFetchErrors {
        // Split subgraph errors into:
        // - errors that belong to a known alias
        // - errors that do not match any alias
        let mut alias_index_by_name: AHashMap<&str, AliasIndex> =
            AHashMap::with_capacity(aliases.len());
        for (alias_index, alias_state) in aliases.iter().enumerate() {
            alias_index_by_name.insert(
                alias_state.alias_spec.alias.as_str(),
                AliasIndex(alias_index),
            );
        }

        let mut errors_by_alias_index: AHashMap<AliasIndex, Vec<GraphQLError>> = AHashMap::new();
        let mut unmatched_errors: Vec<GraphQLError> = Vec::new();

        let Some(response_errors) = response_errors else {
            return BatchFetchErrors::default();
        };

        for mut error in response_errors {
            let maybe_alias = error.path.as_ref().and_then(|path| {
                path.segments.first().and_then(|segment| match segment {
                    GraphQLErrorPathSegment::String(alias) => Some(alias.as_str()),
                    _ => None,
                })
            });

            let Some(alias) = maybe_alias else {
                unmatched_errors.push(error);
                continue;
            };

            let Some(alias_index) = alias_index_by_name.get(alias) else {
                unmatched_errors.push(error);
                continue;
            };

            if let Some(path) = error.path.as_mut() {
                // Subgraph batch errors use alias names like "_e0".
                // Our error normalizer (GraphQLError::normalize_entity_error)
                // expects paths like ["_entities", index, ...].
                // So we replace the first path segment with "_entities".
                // Before: ["_e0", 2, "price"]
                // After : ["_entities", 2, "price"]
                if let Some(GraphQLErrorPathSegment::String(first)) = path.segments.first_mut() {
                    *first = "_entities".to_string();
                }
            }

            errors_by_alias_index
                .entry(*alias_index)
                .or_default()
                .push(error);
        }

        BatchFetchErrors {
            by_alias_index: errors_by_alias_index,
            unmatched: unmatched_errors,
        }
    }

    fn collect_batched_entities_by_alias(
        response_data: &mut Value<'exec>,
        aliases: &[AliasBatchState<'exec>],
    ) -> AHashMap<AliasIndex, Vec<Value<'exec>>> {
        // Take entity arrays from response data once per alias.
        // This avoids repeated lookups/mutations on response data.
        let mut entities_by_alias: AHashMap<AliasIndex, Vec<Value<'exec>>> =
            AHashMap::with_capacity(aliases.len());

        for (alias_index, alias_state) in aliases.iter().enumerate() {
            let Some(entities) =
                response_data.take_entities_by_key(alias_state.alias_spec.alias.as_str())
            else {
                continue;
            };
            entities_by_alias.insert(AliasIndex(alias_index), entities);
        }

        entities_by_alias
    }

    /// Merge one alias's returned entities back into `ctx.data`.
    fn merge_batch_alias_entities<'alias>(
        &self,
        ctx: &mut ExecutionContext<'exec>,
        alias_state: &'alias AliasBatchState<'exec>,
        entities: Option<&mut Vec<Value<'exec>>>,
        alias_errors: Option<&[GraphQLError]>,
    ) -> Option<HashMap<usize, Vec<GraphQLErrorPath>>> {
        let has_alias_errors = alias_errors.is_some();
        let mut entity_index_error_map = has_alias_errors.then(HashMap::new);
        let Some(entities) = entities else {
            return entity_index_error_map;
        };

        if let Some(output_rewrites) = alias_state.alias_spec.output_rewrites.as_ref() {
            for output_rewrite in output_rewrites {
                for entity in entities.iter_mut() {
                    output_rewrite.rewrite(&self.schema_metadata.possible_types, entity);
                }
            }
        }

        if alias_state.entity_count == 0 {
            return entity_index_error_map;
        }

        let mut merger = EntityMerger::new(
            entities,
            alias_state
                .paths
                .iter()
                .flat_map(|path_state| path_state.target_entities.iter())
                .filter_map(|entity| alias_state.positions.get(*entity)),
        );

        // We walk each merge path
        for path_state in &alias_state.paths {
            let mut index = 0;
            let normalized_path = path_state.merge_path;
            let initial_error_path = has_alias_errors
                // Small extra capacity for path segments that will be appended later.
                .then(|| GraphQLErrorPath::with_capacity(normalized_path.len() + 2));

            // For each visited target:
            traverse_and_callback_mut(
                &mut ctx.data,
                normalized_path.as_slice(),
                self.schema_metadata,
                initial_error_path,
                &mut |target_data, error_path| {
                    let entity = path_state.target_entities.get(index).copied().flatten();
                    index += 1;

                    if let Some(entity_index) = alias_state.positions.get(entity) {
                        // If this alias has errors, we also collect target paths
                        // so one subgraph error can be copied to all matching targets.
                        if let (Some(error_path), Some(entity_index_error_map)) =
                            (error_path, entity_index_error_map.as_mut())
                        {
                            let error_paths = entity_index_error_map
                                .entry(entity_index)
                                .or_insert_with(Vec::new);
                            error_paths.push(error_path);
                        }
                        merger.merge_into(target_data, entity_index);
                    }
                },
            );
        }

        entity_index_error_map
    }

    // The preperation includes:
    // - building one `_entities` input list for each alias
    // - remembering where each item came from (so we can put results back)
    //
    // Returns one request ("wave") per group of contextual argument values, without contexts
    // that's at most one.
    #[cfg(test)]
    fn prepare_batch_fetch_job_state(
        &self,
        entity_batch: &'exec EntityBatch,
        data: &Value<'exec>,
        subgraph_keys: Option<&KeysByType>,
        copy_into: Option<&mut Vec<Copies<'exec, 'exec>>>,
    ) -> Vec<BatchWave<'exec>> {
        let groups = self.collect_batch_groups(entity_batch, data, subgraph_keys, copy_into, false);
        Self::batch_waves(entity_batch, groups, None)
    }

    /// Each alias's context groups and the entities of each of its paths. `spans` records where
    /// each representation sits, which only the response cache needs.
    fn collect_batch_groups(
        &self,
        entity_batch: &'exec EntityBatch,
        data: &Value<'exec>,
        subgraph_keys: Option<&KeysByType>,
        mut copy_into: Option<&mut Vec<Copies<'exec, 'exec>>>,
        spans: bool,
    ) -> BatchGroups<'exec> {
        entity_batch
            .aliases
            .iter()
            .map(|alias_spec| {
                // an alias that's off sends `[]`
                if !self.runs(alias_spec.run_if.as_deref()) {
                    return (Vec::new(), Vec::new());
                }
                let Collected {
                    groups,
                    targets,
                    copies,
                } = collect_context_entities(
                    data,
                    alias_spec.merge_paths.iter(),
                    &alias_spec.requires,
                    alias_spec.input_rewrites.as_deref(),
                    &alias_spec.context,
                    &self.schema_metadata.possible_types,
                    subgraph_keys,
                    alias_spec
                        .entity_reuse
                        .as_deref()
                        .filter(|_| copy_into.is_some()),
                    spans,
                );
                if let Some(copy_into) = copy_into.as_deref_mut().filter(|_| !copies.is_empty()) {
                    copy_into.push(Copies {
                        paths: alias_spec
                            .merge_paths
                            .iter()
                            .zip(targets.iter().cloned())
                            .collect(),
                        copies,
                    });
                }
                (groups, targets)
            })
            .collect()
    }

    /// One request ("wave") per context group index. With the response cache, `misses` says
    /// which entities of each alias and group are still sent, by alias then group.
    fn batch_waves(
        entity_batch: &'exec EntityBatch,
        mut prepared: BatchGroups<'exec>,
        misses: Option<(&EntitySlots, &[u32])>,
    ) -> Vec<BatchWave<'exec>> {
        let wave_count = prepared
            .iter()
            .map(|(groups, _)| groups.len())
            .max()
            .unwrap_or_default();
        let mut waves = Vec::with_capacity(wave_count);
        for wave in 0..wave_count {
            let mut raw_variable_values: Vec<(&'exec str, Vec<u8>)> =
                Vec::with_capacity(entity_batch.aliases.len());
            let mut aliases = Vec::with_capacity(entity_batch.aliases.len());
            for (alias_index, (alias_spec, (groups, path_entities))) in
                entity_batch.aliases.iter().zip(&mut prepared).enumerate()
            {
                // an alias with fewer groups still needs its context variables, it just sends no
                // representations. it borrows them from its first group, so that one is copied,
                // every other group is read once and can be moved out.
                let has_fewer_groups = groups.len() < wave_count;
                if let Some(group) = groups.get_mut(wave) {
                    if wave == 0 && has_fewer_groups {
                        raw_variable_values.extend(group.variables.iter().cloned());
                    } else {
                        raw_variable_values.extend(std::mem::take(&mut group.variables));
                    }
                } else if let Some(first) = groups.first() {
                    raw_variable_values.extend(first.variables.iter().cloned());
                } else {
                    for name in FetchContext::group_variables(&alias_spec.context) {
                        if !raw_variable_values
                            .iter()
                            .any(|(existing, _)| *existing == name)
                        {
                            raw_variable_values.push((name, b"null".to_vec()));
                        }
                    }
                }
                let group_count = groups.len();
                let mut group = groups.get_mut(wave);
                let variable_name = alias_spec.representations_variable_name.as_str();
                if !raw_variable_values
                    .iter()
                    .any(|(name, _)| *name == variable_name)
                {
                    let representations = group
                        .as_mut()
                        .map(|group| std::mem::take(&mut group.representations))
                        .unwrap_or_else(|| b"[]".to_vec());
                    raw_variable_values.push((variable_name, representations));
                }
                let positions = match misses {
                    None => {
                        EntityPositions::Offsets(single_context_group_offsets(wave, group_count))
                    }
                    Some((slots, positions)) => EntityPositions::Table(PositionTable::only_group(
                        group_count,
                        wave,
                        positions[slots.range(alias_index, wave..wave + 1)].to_vec(),
                    )),
                };
                aliases.push(AliasBatchState {
                    alias_spec,
                    entity_count: group.map_or(0, |group| group.count),
                    positions,
                    paths: alias_spec
                        .merge_paths
                        .iter()
                        .zip(path_entities.iter())
                        .map(|(merge_path, target_entities)| AliasPathState {
                            merge_path,
                            target_entities: Arc::clone(target_entities),
                        })
                        .collect(),
                });
            }
            if aliases.iter().any(|alias| alias.entity_count > 0) {
                waves.push(BatchWave {
                    wave,
                    variables: raw_variable_values,
                    aliases,
                });
            }
        }

        waves
    }

    /// The response cache for a fetch to `subgraph_name`, when it's on for it.
    fn cache_for(&self, subgraph_name: &str) -> Option<FetchCache<'exec>> {
        let request = self.response_cache?;
        Some(FetchCache {
            request,
            policy: request.policy(subgraph_name)?,
            schema_hash: self
                .schema_metadata
                .subgraph_schema_hashes
                .get(subgraph_name)?,
        })
    }

    /// The subgraph request's headers, after header propagation.
    fn subgraph_request_headers(
        &self,
        subgraph_name: &'exec str,
        affected_path: Option<ResponsePathRef<'exec>>,
    ) -> Result<HeaderMap, PlanExecutionError> {
        // TODO: We could optimize header map creation by caching them per service name
        let mut headers_map = HeaderMap::new();
        modify_subgraph_request_headers(
            self.headers_plan,
            subgraph_name,
            self.client_request,
            &mut headers_map,
        )
        .with_plan_context(LazyPlanContext {
            subgraph_name: || Some(subgraph_name.to_string()),
            affected_path: || affected_path.map(|p| p.to_string()),
        })?;
        Ok(headers_map)
    }

    /// The tags of an entity entry, from its representation: its subgraph and type, its
    /// `@key`s, and its `@cacheTag`s. `Err` when a `@cacheTag` can't be built.
    fn entity_tags(
        &self,
        subgraph_name: &str,
        indexes: IndexSet,
        representation: &[u8],
    ) -> Result<Vec<Tag>, UnmatchedTags> {
        let formats = &self.schema_metadata.cache_tag_formats;
        // cache tags are always built, but only an entity `@cacheTag` reads the representation
        if !indexes.entity && !indexes.type_ && !formats.has_entity_formats(subgraph_name) {
            return Ok(vec![Tag::Subgraph(subgraph_name.into())]);
        }
        let representation: sonic_rs::Value =
            sonic_rs::from_slice(representation).map_err(|_| UnmatchedTags)?;
        let typename = representation
            .get("__typename")
            .and_then(|typename| typename.as_str())
            .ok_or(UnmatchedTags)?;
        let mut tags = if indexes.entity {
            representation_entity_tags(
                typename,
                &representation,
                self.schema_metadata
                    .entity_keys
                    .shapes_of_subgraph(subgraph_name),
            )
        } else {
            Vec::new()
        };
        let subgraph: Arc<str> = subgraph_name.into();
        tags.extend(
            formats
                .entity_tags(subgraph_name, typename, &representation)?
                .into_iter()
                .map(|tag| Tag::CacheTag {
                    subgraph: Arc::clone(&subgraph),
                    tag: tag.into(),
                }),
        );
        tags.push(Tag::Type {
            subgraph: Arc::clone(&subgraph),
            type_name: typename.into(),
        });
        tags.push(Tag::Subgraph(subgraph));
        Ok(tags)
    }

    /// The tags of a root entry, besides its subgraph: the entities in its data and the
    /// `@cacheTag`s of its root fields.
    fn root_tags(
        &self,
        subgraph_name: &str,
        indexes: IndexSet,
        plans: &FetchCachePlans,
        operation: &SubgraphFetchOperation,
        response: &SubgraphResponse,
    ) -> Result<Vec<Tag>, UnmatchedTags> {
        let keys = self
            .schema_metadata
            .entity_keys
            .shapes_of_subgraph(subgraph_name);
        let root_operation = plans
            .root_tag_plan(|| {
                RootTagPlan::compile(&operation.document_str, self.schema_metadata, keys)
            })
            .ok_or(UnmatchedTags)?;
        let mut tags = if indexes.entity {
            root_operation.entity_tags(
                &response.data,
                self.schema_metadata
                    .query_type_name
                    .as_deref()
                    .unwrap_or("Query"),
                self.schema_metadata,
                keys,
            )
        } else {
            Vec::new()
        };
        // cache tags are always built, whatever the indexes
        let subgraph: Arc<str> = subgraph_name.into();
        let cache_tags = root_operation.cache_tags(
            &self.schema_metadata.cache_tag_formats,
            subgraph_name,
            self.variable_values.as_ref(),
        )?;
        tags.extend(cache_tags.into_iter().map(|tag| Tag::CacheTag {
            subgraph: Arc::clone(&subgraph),
            tag: tag.into(),
        }));
        Ok(tags)
    }

    /// Rule 4 of the store decision: the request identifies a user.
    /// Whether the subgraph can tell who's asking. RFC 9111 3.5 only names `Authorization`,
    /// but a session cookie identifies a user just as well.
    fn had_credentials(&self, headers: &HeaderMap) -> bool {
        headers.contains_key(http::header::AUTHORIZATION)
            || headers.contains_key(http::header::PROXY_AUTHORIZATION)
            || headers.contains_key(http::header::COOKIE)
            || self.jwt_forwarding_plan.is_some()
    }

    /// The URL the fetch goes to, for the cache key. `None` when it can't be resolved: the
    /// fetch then skips the cache and fails as it would without it.
    // ponytail: an endpoint expression runs again when the request is sent, so a
    // non-deterministic one only costs hits. pass the resolved URL down if that matters
    fn cache_endpoint(&self, subgraph_name: &str) -> Option<Arc<str>> {
        self.executors
            .resolve_endpoint(subgraph_name, self.client_request)
            .ok()
    }

    /// The client's `extensions` sent to subgraphs. None are forwarded yet. Forwarding must
    /// send exactly these, since they're part of the response cache key: a field a subgraph
    /// gets but the key doesn't cover lets requests that differ in it share an entry.
    fn forwarded_extensions(&self) -> Option<&'exec SubgraphRequestExtensions> {
        None
    }

    /// Every variable the fetch uses, sorted by name, serialized for the cache key with object
    /// fields sorted, so the order a client sent them in never splits entries. `None` for one
    /// the request left out.
    fn key_variables(
        &self,
        usages: Option<&'exec BTreeSet<String>>,
    ) -> Vec<(&'exec str, Option<Vec<u8>>)> {
        let values = self.variable_values.as_ref();
        usages
            .into_iter()
            .flatten()
            .map(|name| {
                let value = values
                    .and_then(|values| values.get(name.as_str()))
                    .map(|value| {
                        let mut out = Vec::new();
                        write_canonical(value, &mut out);
                        out
                    });
                (name.as_str(), value)
            })
            .collect()
    }

    /// A root fetch through the cache: a hit skips the subgraph, a miss is sent as usual and
    /// carries what's needed to store its response.
    async fn prepare_cached_fetch_job(
        &self,
        cache: FetchCache<'exec>,
        plans: &Arc<FetchCachePlans>,
        opts: PrepareExecutionJobOpts<'exec>,
    ) -> Result<ExecutionJob<'exec>, PlanExecutionError> {
        let subgraph_name = opts.subgraph_name;
        let Some(endpoint) = self.cache_endpoint(subgraph_name) else {
            return self.prepare_execution_job(opts).await;
        };
        let headers = self.subgraph_request_headers(subgraph_name, opts.affected_path)?;
        let variables = self.key_variables(opts.variable_usages);
        let variables: Vec<(&str, Option<&[u8]>)> = variables
            .iter()
            .map(|(name, value)| (*name, value.as_deref()))
            .collect();
        let pair = KeyBuilder::new(
            subgraph_name,
            &endpoint,
            cache.schema_hash,
            &plans.digest.0,
            &variables,
            &headers,
            &cache.policy.key_headers,
            self.forwarded_extensions(),
            cache.request.scope_id(cache.policy),
        )
        .root(
            self.schema_metadata
                .query_type_name
                .as_deref()
                .unwrap_or("Query"),
        );

        let hit = cache
            .request
            .lookup(subgraph_name, &[&pair])
            .await
            .pop()
            .flatten();
        let hit_response = hit
            .as_ref()
            .and_then(|entry| root_hit_response(entry, opts.custom_scalar_paths));
        cache.request.record_hits(
            subgraph_name,
            FetchKind::Root,
            1,
            usize::from(hit_response.is_some()),
        );
        if let (Some(entry), Some(response)) = (hit, hit_response) {
            return Ok(ExecutionJob::Fetch {
                subgraph_name,
                operation: opts.operation,
                response,
                output_rewrites: opts.output_rewrites,
                merge_path: opts.affected_path,
                cache: cache
                    .request
                    .collects_cdn_labels()
                    .then(|| JobCache::Hit(HitLabels::new([&pair], [entry.as_ref()]))),
            });
        }

        let had_credentials = self.had_credentials(&headers);
        let mut job = self
            .prepare_execution_job(PrepareExecutionJobOpts {
                headers: Some(headers),
                ..opts
            })
            .await?;
        if let ExecutionJob::Fetch { cache, .. } = &mut job {
            *cache = Some(JobCache::Miss(RootMiss {
                key: pair,
                plans: Arc::clone(plans),
                had_credentials,
            }));
        }
        Ok(job)
    }

    /// An entity fetch through the cache. Every representation is looked up in one round
    /// trip. The hits become one job, the misses are sent as usual, and both are merged like
    /// any other response.
    async fn prepare_cached_flatten_job(
        &self,
        cache: FetchCache<'exec>,
        flatten_node: &'exec FlattenNode,
        fetch_node: &'exec FetchNode,
        mut groups: Vec<ContextGroup<'exec>>,
        target_entities: TargetEntities,
    ) -> Result<ExecutionJob<'exec>, PlanExecutionError> {
        let subgraph_name = fetch_node.service_name.as_str();
        let headers =
            self.subgraph_request_headers(subgraph_name, Some(flatten_node.path.as_ref()))?;
        let had_credentials = self.had_credentials(&headers);
        let plans = fetch_node.response_cache.get(&fetch_node.operation);
        let slots = EntitySlots::new([groups.as_slice()]);
        let (keys, hits) = self
            .look_up_entities(
                cache,
                subgraph_name,
                &headers,
                &[KeyedAlias {
                    operation_digest: &plans.digest,
                    variable_usages: fetch_node.variable_usages.as_ref(),
                    groups: groups.as_slice(),
                }],
                &slots,
            )
            .await;

        let (mut hit_positions, hit_lists) = hit_positions(&hits, &slots);
        let hit_response = match hit_lists.first() {
            Some(hits) if !hits.is_empty() => entity_hits_response(
                &[("_entities", hits.as_slice())],
                fetch_node.custom_scalar_paths.as_ref(),
            ),
            _ => None,
        };
        if hit_response.is_none() {
            hit_positions.fill(NOT_SENT);
        }
        // hits that go to the subgraph after all count as misses
        cache.request.record_hits(
            subgraph_name,
            FetchKind::Entity,
            keys.iter().flatten().count(),
            if hit_response.is_some() {
                hit_lists.iter().map(Vec::len).sum()
            } else {
                0
            },
        );
        let hit_labels = cache
            .request
            .collects_cdn_labels()
            .then(|| JobCache::Hit(hit_labels(&keys, &hits)));

        // the misses go out like an uncached Flatten
        let mut misses = self.split_misses(
            subgraph_name,
            cache.request.indexes(subgraph_name),
            groups.iter_mut(),
            &slots,
            keys,
            &hit_positions,
        );
        let mut jobs = Vec::new();
        if let Some(response) = hit_response {
            jobs.push(Ok(ExecutionJob::FlattenFetch {
                operation: &fetch_node.operation,
                flatten_node_path: &flatten_node.path,
                response,
                subgraph_name,
                target_entities: Arc::clone(&target_entities),
                positions: EntityPositions::Table(slots.table(0, &hit_positions)),
                output_rewrites: fetch_node.output_rewrites.as_deref(),
                cache: hit_labels,
            }));
        }

        let requests: Vec<_> = self
            .prepare_flatten_requests(fetch_node, groups)
            .into_iter()
            .map(|request| {
                let offsets = &request.merge;
                // each miss's position in this request's response, slot by slot
                let mut positions = vec![NOT_SENT; slots.len()];
                let mut miss = EntityMiss {
                    keys: Vec::new(),
                    plans: Arc::clone(plans),
                    had_credentials,
                    tags: Vec::new(),
                };
                // the response holds the groups it sent, in group order. A group goes out in
                // one request only, so its keys and tags move there.
                for (group, offset) in offsets
                    .iter()
                    .enumerate()
                    .filter_map(|(group, offset)| Some((group, (*offset)?)))
                {
                    let range = slots.range(0, group..group + 1);
                    for (position, miss) in positions[range.clone()]
                        .iter_mut()
                        .zip(&misses.positions[range])
                    {
                        if *miss != NOT_SENT {
                            *position = *miss + offset as u32;
                        }
                    }
                    misses.take(0, group..group + 1, &mut miss);
                }
                self.flatten_request_job(
                    flatten_node,
                    fetch_node,
                    request,
                    Arc::clone(&target_entities),
                    EntityPositions::Table(slots.table(0, &positions)),
                    Some((headers.clone(), miss)),
                )
            })
            .collect();
        jobs.extend(futures::future::join_all(requests).await);
        Ok(ExecutionJob::Group(jobs))
    }

    /// A BatchFetch through the cache, like [`Self::prepare_cached_flatten_job`] for each
    /// alias. Every representation of every alias is looked up in one round trip. The hits
    /// become one job, the misses go out in the usual waves, and an alias with no misses
    /// sends no representations.
    async fn prepare_cached_batch_job(
        &self,
        cache: FetchCache<'exec>,
        batch_fetch_node: &'exec BatchFetchNode,
        unbatched: Vec<&'exec UnbatchedFetch>,
        mut prepared: BatchGroups<'exec>,
    ) -> Result<ExecutionJob<'exec>, PlanExecutionError> {
        let subgraph_name = batch_fetch_node.service_name.as_str();
        let batch_aliases = &batch_fetch_node.entity_batch.aliases;
        let headers = self.subgraph_request_headers(subgraph_name, None)?;
        let had_credentials = self.had_credentials(&headers);
        // keys come from the unbatched fetches, hints from the batch's own operation
        let plans = batch_fetch_node
            .response_cache
            .get(&batch_fetch_node.operation);
        let slots = EntitySlots::new(prepared.iter().map(|(groups, _)| groups.as_slice()));
        // an alias is keyed by the fetch it was merged from, like that fetch would be as a
        // Flatten, so the two share entries
        let aliases: Vec<_> = unbatched
            .iter()
            .zip(&prepared)
            .map(|(unbatched, (groups, _))| KeyedAlias {
                operation_digest: &unbatched.operation_digest,
                variable_usages: unbatched.variable_usages.as_ref(),
                groups: groups.as_slice(),
            })
            .collect();
        let (keys, mut hits) = self
            .look_up_entities(cache, subgraph_name, &headers, &aliases, &slots)
            .await;
        let variables: SmallVec<[&str; 4]> = batch_aliases
            .iter()
            .map(|alias| alias.representations_variable_name.as_str())
            .collect();
        keep_shared_lists_equal(&mut hits, &slots, &variables);

        let (mut hit_positions, hit_lists) = hit_positions(&hits, &slots);
        let named_lists: Vec<(&str, &[&crate::response_cache::store::CachedEntry])> = batch_aliases
            .iter()
            .zip(&hit_lists)
            .filter(|(_, hits)| !hits.is_empty())
            .map(|(alias_spec, hits)| (alias_spec.alias.as_str(), hits.as_slice()))
            .collect();
        let hit_response = if named_lists.is_empty() {
            None
        } else {
            entity_hits_response(&named_lists, batch_fetch_node.custom_scalar_paths.as_ref())
        };
        if hit_response.is_none() {
            hit_positions.fill(NOT_SENT);
        }
        // hits that go to the subgraph after all count as misses
        cache.request.record_hits(
            subgraph_name,
            FetchKind::Entity,
            keys.iter().flatten().count(),
            if hit_response.is_some() {
                hit_lists.iter().map(Vec::len).sum()
            } else {
                0
            },
        );
        let hit_labels = cache
            .request
            .collects_cdn_labels()
            .then(|| JobCache::Hit(hit_labels(&keys, &hits)));

        let mut misses = self.split_misses(
            subgraph_name,
            cache.request.indexes(subgraph_name),
            prepared
                .iter_mut()
                .flat_map(|(groups, _)| groups.iter_mut()),
            &slots,
            keys,
            &hit_positions,
        );

        let mut jobs = Vec::new();
        if let Some(response) = hit_response {
            let aliases = batch_aliases
                .iter()
                .zip(&prepared)
                .zip(&hit_lists)
                .enumerate()
                .filter(|(_, (_, hits))| !hits.is_empty())
                .map(
                    |(alias, ((alias_spec, (_, path_entities)), hits))| AliasBatchState {
                        alias_spec,
                        entity_count: hits.len(),
                        positions: EntityPositions::Table(slots.table(alias, &hit_positions)),
                        paths: alias_spec
                            .merge_paths
                            .iter()
                            .zip(path_entities)
                            .map(|(merge_path, target_entities)| AliasPathState {
                                merge_path,
                                target_entities: Arc::clone(target_entities),
                            })
                            .collect(),
                    },
                )
                .collect();
            jobs.push(Ok(ExecutionJob::BatchFetch {
                subgraph_name,
                operation: &batch_fetch_node.operation,
                response,
                aliases,
                cache: hit_labels,
            }));
        }

        let waves = Self::batch_waves(
            &batch_fetch_node.entity_batch,
            prepared,
            Some((&slots, &misses.positions)),
        );
        // the context group each wave sends, by position
        let wave_groups: Vec<usize> = waves.iter().map(|wave| wave.wave).collect();
        let requests: Vec<_> = self
            .prepare_batch_requests(batch_fetch_node, waves)
            .into_iter()
            .map(|request| {
                // each alias's misses, in the order its entities come back: wave by wave. The
                // groups between the request's first and last wave that it skips have no
                // misses, so each alias's misses are one run.
                let (aliases, sent) = &request.merge;
                let groups = match (wave_groups.get(sent.start), wave_groups.get(sent.end - 1)) {
                    (Some(first), Some(last)) => *first..*last + 1,
                    _ => 0..0,
                };
                let mut miss = EntityMiss {
                    keys: Vec::new(),
                    plans: Arc::clone(plans),
                    had_credentials,
                    tags: Vec::new(),
                };
                for index in 0..aliases.len() {
                    misses.take(index, groups.clone(), &mut miss);
                }
                self.batch_request_job(batch_fetch_node, request, Some((headers.clone(), miss)))
            })
            .collect();
        jobs.extend(futures::future::join_all(requests).await);
        Ok(ExecutionJob::Group(jobs))
    }

    /// Keys every representation of an entity fetch and looks them all up in one round trip.
    /// `aliases` hold each alias's operation digest, client variables and context groups, a
    /// group's context values are part of its keys. Returns each slot's key and hit.
    async fn look_up_entities(
        &self,
        cache: FetchCache<'exec>,
        subgraph_name: &str,
        headers: &HeaderMap,
        aliases: &[KeyedAlias<'_, 'exec>],
        slots: &EntitySlots,
    ) -> (
        Vec<Option<CacheKeyPair>>,
        Vec<Option<Arc<crate::response_cache::store::CachedEntry>>>,
    ) {
        let Some(endpoint) = self.cache_endpoint(subgraph_name) else {
            return (vec![None; slots.len()], vec![None; slots.len()]);
        };
        let scope = cache.request.scope_id(cache.policy);
        let mut keys = Vec::with_capacity(slots.len());
        for alias in aliases {
            let usages = self.key_variables(alias.variable_usages);
            for group in alias.groups {
                let mut variables: Vec<(&str, Option<&[u8]>)> = usages
                    .iter()
                    .map(|(name, value)| (*name, value.as_deref()))
                    .chain(
                        group
                            .variables
                            .iter()
                            .map(|(name, value)| (*name, Some(value.as_slice()))),
                    )
                    .collect();
                variables.sort_unstable_by_key(|(name, _)| *name);
                let builder = KeyBuilder::new(
                    subgraph_name,
                    &endpoint,
                    cache.schema_hash,
                    &alias.operation_digest.0,
                    &variables,
                    headers,
                    &cache.policy.key_headers,
                    self.forwarded_extensions(),
                    scope,
                );
                keys.extend(
                    group
                        .spans
                        .iter()
                        .map(|span| builder.entity(&group.representations[span.clone()])),
                );
            }
        }
        let (keyed, lookup): (Vec<usize>, Vec<&CacheKeyPair>) = keys
            .iter()
            .enumerate()
            .filter_map(|(slot, key)| Some((slot, key.as_ref()?)))
            .unzip();
        let found = cache.request.lookup(subgraph_name, &lookup).await;
        let mut hits = vec![None; keys.len()];
        for (slot, entry) in keyed.into_iter().zip(found) {
            hits[slot] = entry;
        }
        (keys, hits)
    }

    /// Takes the misses out of `groups`, which run in slot order, renumbered. Their tags are
    /// built from the representations first.
    fn split_misses<'g>(
        &self,
        subgraph_name: &str,
        indexes: IndexSet,
        groups: impl Iterator<Item = &'g mut ContextGroup<'exec>>,
        slots: &EntitySlots,
        keys: Vec<Option<CacheKeyPair>>,
        hit_positions: &[u32],
    ) -> EntityMisses
    where
        'exec: 'g,
    {
        let mut misses = EntityMisses {
            keys: Vec::new(),
            tags: Vec::new(),
            slots: EntitySlots {
                aliases: slots.aliases.clone(),
                groups: Vec::with_capacity(slots.groups.len()),
            },
            positions: vec![NOT_SENT; slots.len()],
        };
        misses.slots.groups.push(0);
        // tags are only read to store the entity or to fill the CDN header
        let needs_tags = self
            .response_cache
            .is_some_and(|cache| cache.writes() || cache.collects_cdn_labels());
        let mut keys = keys.into_iter();
        let mut slot = 0;
        for group in groups {
            let first = slot;
            let mut kept = 0;
            for span in &group.spans {
                let key = keys.next().flatten();
                if hit_positions[slot] == NOT_SENT {
                    misses.positions[slot] = kept;
                    kept += 1;
                    misses.keys.push(key);
                    misses.tags.push(match needs_tags {
                        true => self.entity_tags(
                            subgraph_name,
                            indexes,
                            &group.representations[span.clone()],
                        ),
                        false => Ok(Vec::new()),
                    });
                }
                slot += 1;
            }
            group.retain(|index| hit_positions[first + index] == NOT_SENT);
            misses.slots.groups.push(misses.keys.len() as u32);
        }
        misses
    }

    /// Sends one request of a BatchFetch and turns its response into a job. With the response
    /// cache, `cache` holds the subgraph request headers its keys were built with, and
    /// whether they identify a user.
    fn batch_request_job<'wave>(
        &'wave self,
        batch_fetch_node: &'exec BatchFetchNode,
        request: PreparedRequest<'exec, BatchMerge<'exec>>,
        cache: Option<(HeaderMap, EntityMiss)>,
    ) -> BoxFuture<'wave, Result<ExecutionJob<'exec>, PlanExecutionError>> {
        let PreparedRequest {
            operation,
            variables,
            custom_scalar_paths,
            merge: (aliases, _),
            unalias,
        } = request;
        let (headers, cache) = match cache {
            Some((headers, miss)) => (Some(headers), Some(JobCache::Miss(miss))),
            None => (None, None),
        };
        self.prepare_execution_job(PrepareExecutionJobOpts {
            subgraph_name: &batch_fetch_node.service_name,
            variable_usages: batch_fetch_node.variable_usages.as_ref(),
            operation_name: self
                .operation_name_factory
                .generate(&batch_fetch_node.service_name, batch_fetch_node.id),
            operation_kind: batch_fetch_node.operation_kind.as_ref(),
            operation,
            output_rewrites: None,
            custom_scalar_paths,
            raw_variable_values: Some(variables),
            affected_path: None,
            headers,
        })
        .map_ok(move |fetch_job| {
            let mut response = fetch_job.response();
            if let Some(unalias) = unalias {
                unalias.apply(&mut response);
            }
            ExecutionJob::BatchFetch {
                operation: &batch_fetch_node.operation,
                subgraph_name: &batch_fetch_node.service_name,
                response,
                aliases,
                cache,
            }
        })
        .boxed()
    }

    /// Sends one request of a Flatten and turns its response into a job.
    fn flatten_request_job<'wave>(
        &'wave self,
        flatten_node: &'exec FlattenNode,
        fetch_node: &'exec FetchNode,
        request: PreparedRequest<'exec, Vec<Option<usize>>>,
        target_entities: TargetEntities,
        positions: EntityPositions,
        cache: Option<(HeaderMap, EntityMiss)>,
    ) -> BoxFuture<'wave, Result<ExecutionJob<'exec>, PlanExecutionError>> {
        let PreparedRequest {
            operation,
            variables,
            custom_scalar_paths,
            unalias,
            ..
        } = request;
        let (headers, cache) = match cache {
            Some((headers, cache)) => (Some(headers), Some(cache)),
            None => (None, None),
        };
        self.prepare_execution_job(PrepareExecutionJobOpts {
            subgraph_name: &fetch_node.service_name,
            variable_usages: fetch_node.variable_usages.as_ref(),
            operation_name: self
                .operation_name_factory
                .generate(&fetch_node.service_name, fetch_node.id),
            operation_kind: fetch_node.operation_kind.as_ref(),
            operation,
            output_rewrites: fetch_node.output_rewrites.as_deref(),
            custom_scalar_paths,
            raw_variable_values: Some(variables),
            affected_path: Some(flatten_node.path.as_ref()),
            headers,
        })
        .map_ok(move |fetch_job| {
            let mut response = fetch_job.response();
            if let Some(unalias) = unalias {
                unalias.apply(&mut response);
            }
            ExecutionJob::FlattenFetch {
                operation: &fetch_node.operation,
                flatten_node_path: &flatten_node.path,
                response,
                subgraph_name: fetch_node.service_name.as_str(),
                target_entities,
                positions,
                output_rewrites: fetch_node.output_rewrites.as_deref(),
                cache: cache.map(JobCache::Miss),
            }
        })
        .boxed()
    }

    async fn prepare_execution_job(
        &self,
        opts: PrepareExecutionJobOpts<'exec>,
    ) -> Result<ExecutionJob<'exec>, PlanExecutionError> {
        let subgraph_operation_span =
            GraphQLSubgraphOperationSpan::new(opts.subgraph_name, &opts.operation.document_str);

        async {
            let subgraph_name_factory = || Some(opts.subgraph_name.to_string());
            let affected_path_factory = || opts.affected_path.map(|p| p.to_string());
            // a cache hit never gets here, so under `only-if-cached` this fetch can't be answered
            if self.response_cache.is_some_and(RequestCache::refuse_fetch) {
                return Err(PlanExecutionError::new(
                    crate::executor::execution::error::PlanExecutionErrorKind::NotInResponseCache,
                    LazyPlanContext {
                        subgraph_name: subgraph_name_factory,
                        affected_path: affected_path_factory,
                    },
                ));
            }
            let headers_map = match opts.headers {
                Some(headers) => headers,
                None => self.subgraph_request_headers(opts.subgraph_name, opts.affected_path)?,
            };
            let variable_refs = select_fetch_variables(self.variable_values, opts.variable_usages);

            let mut subgraph_request = SubgraphExecutionRequest {
                query: &opts.operation.document_str,
                document_name_write_pos: opts.operation.name_write_position,
                dedupe: self.dedupe_subgraph_requests,
                operation_name: opts.operation_name,
                variables: variable_refs,
                raw_variable_values: opts.raw_variable_values,
                headers: headers_map,
                extensions: None,
                custom_scalar_paths: opts.custom_scalar_paths,
                response_shape: opts.operation.response_shape.as_deref(),
                connection_fingerprint: self.connection_fingerprint,
                query_hash: Some((&opts.operation.document_str, opts.operation.query_hash())),
                is_query: matches!(opts.operation_kind, Some(OperationKind::Query)),
            };

            let client_document_hash_str = opts.operation.hash.to_string();
            subgraph_operation_span.record_operation_identity(GraphQLSpanOperationIdentity {
                name: subgraph_request.operation_name.as_deref(),
                operation_type: match opts.operation_kind {
                    Some(OperationKind::Query) | None => "query",
                    Some(OperationKind::Mutation) => "mutation",
                    Some(OperationKind::Subscription) => "subscription",
                },
                client_document_hash: &client_document_hash_str,
            });

            if let Some(jwt_forwarding_plan) = &self.jwt_forwarding_plan {
                subgraph_request.add_request_extensions_field(
                    jwt_forwarding_plan.extension_field_name.clone(),
                    jwt_forwarding_plan.extension_field_value.clone(),
                );
            }

            let mut response = self
                .executors
                .execute(
                    opts.subgraph_name,
                    subgraph_request,
                    self.client_request,
                    self.plugin_req_state,
                    self.demand_control_context.as_deref(),
                )
                .await
                .with_plan_context(LazyPlanContext {
                    subgraph_name: subgraph_name_factory,
                    affected_path: affected_path_factory,
                })?;

            if let Some(errors) = &response.errors {
                if !errors.is_empty() {
                    subgraph_operation_span.record_error_count(errors.len());
                    subgraph_operation_span
                        .record_errors(|| errors.iter().map(|e| e.into()).collect());
                }
            }

            if let Some(status) = &response.status {
                if !status.is_success() {
                    response.append_error(GraphQLError::create_from_status_code(
                        status,
                        opts.subgraph_name,
                    ));
                }
            }

            Ok(ExecutionJob::Fetch {
                subgraph_name: opts.subgraph_name,
                operation: opts.operation,
                response,
                output_rewrites: opts.output_rewrites,
                merge_path: opts.affected_path,
                cache: None,
            })
        }
        .inspect_err(|err: &PlanExecutionError| {
            subgraph_operation_span.record_error_count(1);
            subgraph_operation_span
                .record_errors(|| vec![ObservedError::from(&GraphQLError::from(err))]);
        })
        .instrument(subgraph_operation_span.clone())
        .await
    }
}

fn select_fetch_variables<'a>(
    variable_values: &'a Option<VariablesMap>,
    variable_usages: Option<&BTreeSet<String>>,
) -> Option<HashMap<&'a str, &'a sonic_rs::Value>> {
    let values = variable_values.as_ref()?;

    variable_usages.map(|variable_usages| {
        variable_usages
            .iter()
            .filter_map(|var_name| {
                values
                    .get_key_value(var_name.as_str())
                    .map(|(key, value)| (key.as_str(), value))
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use crate::executor::{
        execution::{
            client_request_details::{ClientRequestDetails, JwtRequestDetails, OperationDetails},
            operation_name::OperationNameFactory,
            plan::Executor,
        },
        execution_context::ExecutionContext,
        extensions::plan::ExtensionsPlan,
        headers::plan::HeaderRulesPlan,
        introspection::schema::SchemaMetadata,
        response::{
            graphql_error::{GraphQLErrorExtensions, GraphQLErrorPath},
            value::Value as ResponseValue,
        },
        SubgraphExecutorMap,
    };

    use super::select_fetch_variables;
    use crate::query_planner::{
        ast::{
            document::Document, operation::PlanningFetchOperation, requires::RequiresSelectionSet,
        },
        planner::plan_nodes::{
            dependencies::PlanSchedule, EntityBatch, EntityBatchAlias, FetchId, FetchNode,
            FlattenNodePath, ParallelNode, PathSegment, PlanNode,
        },
        utils::parsing::parse_operation,
    };
    use crate::telemetry::TelemetryContext;
    use dashmap::DashMap;
    use graphql_tools::parser::query::{self, Definition};
    use ntex::http::HeaderMap;
    use sonic_rs::Value;
    use std::{
        collections::{BTreeSet, HashMap},
        sync::{mpsc::channel, Arc},
        time::Duration,
        vec,
    };

    fn value_from_number(n: i32) -> Value {
        sonic_rs::from_str(&n.to_string()).unwrap()
    }

    fn parse_document(query: &str) -> Document {
        let document = parse_operation(query);
        let mut operation = None;
        let mut fragments = Vec::new();

        for definition in document.definitions {
            match definition {
                Definition::Operation(current_operation) => {
                    if operation.is_none() {
                        operation = Some(current_operation.into());
                    }
                }
                Definition::Fragment(fragment) => fragments.push(fragment.into()),
            }
        }

        Document {
            operation: operation.expect("operation definition should exist"),
            fragments,
        }
    }

    #[test]
    fn select_fetch_variables_only_used_variables() {
        let mut variable_values_map = HashMap::new();
        variable_values_map.insert("used".to_string(), value_from_number(1));
        variable_values_map.insert("unused".to_string(), value_from_number(2));
        let variable_values = Some(variable_values_map);

        let mut usages = BTreeSet::new();
        usages.insert("used".to_string());

        let selected = select_fetch_variables(&variable_values, Some(&usages)).unwrap();

        assert_eq!(selected.len(), 1);
        assert!(selected.contains_key("used"));
        assert!(!selected.contains_key("unused"));
    }

    #[test]
    fn select_fetch_variables_ignores_missing_usage_entries() {
        let mut variable_values_map = HashMap::new();
        variable_values_map.insert("present".to_string(), value_from_number(3));
        let variable_values = Some(variable_values_map);

        let mut usages = BTreeSet::new();
        usages.insert("present".to_string());
        usages.insert("missing".to_string());

        let selected = select_fetch_variables(&variable_values, Some(&usages)).unwrap();

        assert_eq!(selected.len(), 1);
        assert!(selected.contains_key("present"));
        assert!(!selected.contains_key("missing"));
    }

    #[test]
    fn select_fetch_variables_for_no_usage_entries() {
        let mut variable_values_map = HashMap::new();
        variable_values_map.insert("unused_1".to_string(), value_from_number(1));
        variable_values_map.insert("unused_2".to_string(), value_from_number(2));

        let variable_values = Some(variable_values_map);

        let selected = select_fetch_variables(&variable_values, None);

        assert!(selected.is_none());
    }
    #[test]
    /**
     * We have the same entity in two different paths ["a", 0] and ["b", 1],
     * and the subgraph response has an error for this entity.
     * So we should duplicate the error for both paths.
     */
    fn normalize_entity_errors_correctly() {
        use crate::executor::response::graphql_error::{GraphQLError, GraphQLErrorPathSegment};
        use std::collections::HashMap;
        let mut ctx = ExecutionContext::default();
        let mut entity_index_error_map: HashMap<usize, Vec<GraphQLErrorPath>> = HashMap::new();
        entity_index_error_map.insert(
            0,
            vec![
                GraphQLErrorPath {
                    segments: vec![
                        GraphQLErrorPathSegment::String("a".to_string()),
                        GraphQLErrorPathSegment::Index(0),
                    ],
                },
                GraphQLErrorPath {
                    segments: vec![
                        GraphQLErrorPathSegment::String("b".to_string()),
                        GraphQLErrorPathSegment::Index(1),
                    ],
                },
            ],
        );
        let response_errors = vec![GraphQLError {
            message: "Error 1".to_string(),
            locations: None,
            path: Some(GraphQLErrorPath {
                segments: vec![
                    GraphQLErrorPathSegment::String("_entities".to_string()),
                    GraphQLErrorPathSegment::Index(0),
                    GraphQLErrorPathSegment::String("field1".to_string()),
                ],
            }),
            extensions: GraphQLErrorExtensions::default(),
        }];
        ctx.handle_errors(
            "subgraph_a",
            None,
            Some(response_errors),
            Some(entity_index_error_map),
        );
        assert_eq!(ctx.errors.len(), 2);
        assert_eq!(ctx.errors[0].message, "Error 1");
        assert_eq!(
            ctx.errors[0].path.as_ref().unwrap().segments,
            vec![
                GraphQLErrorPathSegment::String("a".to_string()),
                GraphQLErrorPathSegment::Index(0),
                GraphQLErrorPathSegment::String("field1".to_string())
            ]
        );
        assert_eq!(ctx.errors[1].message, "Error 1");
        assert_eq!(
            ctx.errors[1].path.as_ref().unwrap().segments,
            vec![
                GraphQLErrorPathSegment::String("b".to_string()),
                GraphQLErrorPathSegment::Index(1),
                GraphQLErrorPathSegment::String("field1".to_string())
            ]
        );
    }

    #[test]
    fn aliases_sharing_a_variable_keep_the_same_misses() {
        use super::{keep_shared_lists_equal, EntitySlots};
        // aliases 0 and 2 share `a`, alias 1 has its own list. One group each.
        let slots = EntitySlots::from_counts([[3], [2], [3]]);
        let mut hits = vec![
            Some(1),
            Some(2),
            None, // alias 0
            Some(3),
            None, // alias 1
            Some(4),
            None,
            Some(5), // alias 2
        ];
        keep_shared_lists_equal(&mut hits, &slots, &["a", "b", "a"]);
        assert_eq!(
            hits,
            vec![Some(1), None, None, Some(3), None, Some(4), None, None]
        );
    }

    #[test]
    fn entity_slots_lay_out_aliases_and_groups() {
        use super::{EntitySlots, PositionTable, NOT_SENT};
        // alias 0: groups of 2 and 1, alias 1: one group of 3
        let slots = EntitySlots::from_counts([vec![2, 1], vec![3]]);
        assert_eq!(slots.len(), 6);
        assert_eq!(slots.range(0, 0..2), 0..3);
        assert_eq!(slots.range(0, 1..5), 2..3);
        assert_eq!(slots.range(1, 0..1), 3..6);
        assert_eq!(slots.range(1, 1..2), 6..6);
        assert_eq!(slots.slot(1, 0, 2), Some(5));
        assert_eq!(slots.slot(1, 1, 0), None);
        assert_eq!(slots.slot(0, 0, 2), None);

        let table = slots.table(0, &[0, NOT_SENT, 1, 9, 9, 9]);
        assert_eq!(table.get(0, 0), Some(0));
        assert_eq!(table.get(0, 1), None);
        assert_eq!(table.get(1, 0), Some(1));
        assert_eq!(table.get(2, 0), None);

        // two waves of an aliased request: the second starts at 2
        let mut merged = PositionTable::only_group(2, 0, vec![0, 1]);
        merged.absorb(PositionTable::only_group(2, 1, vec![NOT_SENT, 0]), 2);
        assert_eq!(merged.get(0, 1), Some(1));
        assert_eq!(merged.get(1, 0), None);
        assert_eq!(merged.get(1, 1), Some(2));
    }

    #[test]
    fn prepare_batch_fetch_job_state_deduplicates_shared_variable_payloads() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let subgraph_endpoint_map = HashMap::from([(
            "inventory".to_string(),
            "http://example.com/graphql".parse().unwrap(),
        )]);

        let executors = SubgraphExecutorMap::from_http_endpoint_map(
            &subgraph_endpoint_map,
            Default::default(),
            Default::default(),
            Default::default(),
            None,
            Arc::new(TelemetryContext::from_propagation_config(
                &Default::default(),
                &Default::default(),
            )),
            Arc::new(DashMap::new()),
        )
        .unwrap();

        let executor = Executor {
            aliased_requests: &crate::executor::execution::context::AliasedRequests::default(),
            mutation_stop: None,
            response_cache: None,
            variable_values: &None,
            schema_metadata: &SchemaMetadata::default(),
            executors: &executors,
            client_request: &ClientRequestDetails {
                method: &http::Method::POST,
                url: &"http://example.com".parse().unwrap(),
                headers: HeaderMap::new().into(),
                operation: OperationDetails {
                    name: None,
                    query: "{ products { upc } }",
                    kind: "query",
                },
                jwt: JwtRequestDetails::Unauthenticated.into(),
                path_params: Default::default(),
            },
            headers_plan: &HeaderRulesPlan::default(),
            extensions_plan: &ExtensionsPlan::default(),
            jwt_forwarding_plan: None,
            dedupe_subgraph_requests: false,
            demand_control_context: None,
            plugin_req_state: None,
            operation_name_factory: &OperationNameFactory::default(),
            connection_fingerprint: None,
        };

        let data: ResponseValue = sonic_rs::from_str(
            r#"{
                "products": [
                    {"__typename": "Product", "upc": "1"},
                    {"__typename": "Product", "upc": "2"}
                ]
            }"#,
        )
        .unwrap();

        fn document_into_selection<'a>(
            doc: query::Document<'a, String>,
        ) -> query::SelectionSet<'a, String> {
            doc.definitions
                .iter()
                .find_map(|def| {
                    let query::Definition::Operation(op) = def else {
                        return None;
                    };
                    match op {
                        query::OperationDefinition::SelectionSet(sel) => Some(sel),
                        query::OperationDefinition::Query(q) => Some(&q.selection_set),
                        query::OperationDefinition::Mutation(m) => Some(&m.selection_set),
                        query::OperationDefinition::Subscription(s) => Some(&s.selection_set),
                    }
                })
                .unwrap()
                .clone()
        }

        /// The selection set from the parser, converted the same way the planner converts it.
        fn requires_from(selection: query::SelectionSet<'_, String>) -> RequiresSelectionSet {
            let set: crate::query_planner::ast::selection_set::SelectionSet = selection.into();
            RequiresSelectionSet::from(&set)
        }

        let requires_query = parse_operation("{ ... on Product { upc } }");
        let requires_selection = document_into_selection(requires_query);

        let shared_var = "__batch_reps_0".to_string();
        let products_path = || -> crate::query_planner::planner::plan_nodes::MergePaths {
            vec![FlattenNodePath::from(vec![
                PathSegment::Field("products".into()),
                PathSegment::List,
            ])]
            .into()
        };
        let entity_batch = EntityBatch {
            aliases: vec![
                EntityBatchAlias {
                    alias: "_e0".to_string(),
                    representations_variable_name: shared_var.clone(),
                    merge_paths: products_path(),
                    requires: requires_from(requires_selection.clone()),
                    input_rewrites: None,
                    output_rewrites: None,
                    context: None,
                    run_if: None,
                    entity_reuse: None,
                    unbatched: None,
                },
                EntityBatchAlias {
                    alias: "_e1".to_string(),
                    representations_variable_name: shared_var,
                    merge_paths: products_path(),
                    requires: requires_from(requires_selection),
                    input_rewrites: None,
                    output_rewrites: None,
                    context: None,
                    run_if: None,
                    entity_reuse: None,
                    unbatched: None,
                },
            ],
        };

        let waves = executor.prepare_batch_fetch_job_state(&entity_batch, &data, None, None);

        assert_eq!(waves.len(), 1);
        let super::BatchWave {
            variables: raw_variable_values,
            aliases,
            ..
        } = &waves[0];
        assert_eq!(aliases.len(), 2);
        assert_eq!(raw_variable_values.len(), 1);
        assert_eq!(raw_variable_values[0].0, "__batch_reps_0");

        let mut entity_batch = entity_batch;
        for (index, alias) in entity_batch.aliases.iter_mut().enumerate() {
            alias.context = crate::query_planner::planner::plan_nodes::FetchContext::new(
                vec![format!("__context_{index}")],
                Some(Vec::new()),
            );
        }
        let waves = executor.prepare_batch_fetch_job_state(&entity_batch, &data, None, None);
        assert_eq!(waves.len(), 1);
        assert!(waves[0]
            .variables
            .contains(&("__context_0", b"null".to_vec())));
        assert!(waves[0]
            .variables
            .contains(&("__context_1", b"null".to_vec())));

        // _e0 gets one group per product and _e1 a single group, so _e1 has fewer groups than
        // there are waves and must send its first group's values in every wave
        use crate::query_planner::planner::plan_nodes::{FetchNodePathSegment, KeyRenamer};
        let data: ResponseValue = sonic_rs::from_str(
            r#"{
                "currency": "USD",
                "products": [
                    {"__typename": "Product", "upc": "1"},
                    {"__typename": "Product", "upc": "2"}
                ]
            }"#,
        )
        .unwrap();
        entity_batch.aliases[0].context =
            crate::query_planner::planner::plan_nodes::FetchContext::new(
                vec!["__context_0".into()],
                Some(vec![KeyRenamer {
                    path: vec![FetchNodePathSegment::Key("upc".into())],
                    rename_key_to: "__context_0".into(),
                }]),
            );
        entity_batch.aliases[1].context =
            crate::query_planner::planner::plan_nodes::FetchContext::new(
                vec!["__context_1".into()],
                Some(vec![KeyRenamer {
                    path: vec![
                        FetchNodePathSegment::Parent,
                        FetchNodePathSegment::Key("currency".into()),
                    ],
                    rename_key_to: "__context_1".into(),
                }]),
            );
        let waves = executor.prepare_batch_fetch_job_state(&entity_batch, &data, None, None);
        assert_eq!(waves.len(), 2);
        for (wave, upc) in waves.iter().zip(["\"1\"", "\"2\""]) {
            assert!(wave
                .variables
                .contains(&("__context_0", upc.as_bytes().to_vec())));
            assert!(wave
                .variables
                .contains(&("__context_1", b"\"USD\"".to_vec())));
        }
    }

    #[tokio::test]
    async fn runs_parallel_jobs_in_parallel() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let mut subgraph_a = mockito::Server::new_async().await;
        let mut subgraph_b = mockito::Server::new_async().await;
        let data = crate::executor::response::value::Value::Null;
        let subgraph_endpoint_map = HashMap::from([
            (
                "subgraph_a".to_string(),
                format!("http://{}/graphql", subgraph_a.host_with_port())
                    .parse()
                    .unwrap(),
            ),
            (
                "subgraph_b".to_string(),
                format!("http://{}/graphql", subgraph_b.host_with_port())
                    .parse()
                    .unwrap(),
            ),
        ]);
        let executor = Executor {
            aliased_requests: &crate::executor::execution::context::AliasedRequests::default(),
            mutation_stop: None,
            response_cache: None,
            variable_values: &None,
            schema_metadata: &SchemaMetadata::default(),
            executors: &SubgraphExecutorMap::from_http_endpoint_map(
                &subgraph_endpoint_map,
                Default::default(),
                Default::default(),
                Default::default(),
                None,
                Arc::new(TelemetryContext::from_propagation_config(
                    &Default::default(),
                    &Default::default(),
                )),
                Arc::new(DashMap::new()),
            )
            .unwrap(),
            client_request: &ClientRequestDetails {
                method: &http::Method::POST,
                url: &"http://example.com".parse().unwrap(),
                headers: HeaderMap::new().into(),
                operation: OperationDetails {
                    name: None,
                    query: "{ from_a from_b }",
                    kind: "query",
                },
                jwt: JwtRequestDetails::Unauthenticated.into(),
                path_params: Default::default(),
            },
            headers_plan: &HeaderRulesPlan::default(),
            extensions_plan: &ExtensionsPlan::default(),
            jwt_forwarding_plan: None,
            dedupe_subgraph_requests: false,
            demand_control_context: None,
            plugin_req_state: None,
            operation_name_factory: &OperationNameFactory::default(),
            connection_fingerprint: None,
        };

        let mock_a = subgraph_a
            .mock("POST", "/graphql")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"data":{"from_a":"value_a"}}"#)
            .create();

        let mut exec_ctx = ExecutionContext {
            data,
            ..Default::default()
        };

        // It is ok to have 'static lifetime here, because `data` is owned by `exec_ctx`, and `exec_ctx` lives for the entire duration of the test,
        // so the reference to `data` will never be dangling.
        let data_ref: &'static crate::executor::response::value::Value<'static> =
            unsafe { std::mem::transmute(&exec_ctx.data) };

        let (sender, receiver) = channel();

        let mock_b = subgraph_b
            .mock("POST", "/graphql")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_chunked_body(move |writer| {
                // We can add some delay here to make sure the parallel execution is actually working
                std::thread::sleep(Duration::from_millis(1000));
                // data should have `from_a` field from subgraph_a's response,
                // so data the merging process does not wait for subgraph_b's response to merge subgraph_a's response
                if let Some(data) = data_ref.as_object() {
                    let from_a_index = data.iter().position(|(k, _)| k == &"from_a");
                    let from_a_value = from_a_index
                        .and_then(|index| data.get(index))
                        .and_then(|(_, v)| v.as_str());
                    if let Some(from_a_value) = from_a_value {
                        sender
                            .send(from_a_value.to_string())
                            .expect("Failed to send from_a value through channel");
                    }
                }
                writer.write_fmt(format_args!(r#"{{"data":{{"from_b":"value_b"}}}}"#))
            })
            .create();

        // two root fetches, neither waits for the other
        let plan = crate::query_planner::planner::plan_nodes::QueryPlan::with_schedule_for_tests(
            Some(PlanNode::Parallel(ParallelNode {
                nodes: vec![
                    PlanNode::Fetch(Box::new(FetchNode {
                        id: FetchId(1),
                        planner_requires: (),
                        service_name: "subgraph_a".to_string(),
                        context: None,
                        run_if: None,
                        defer: None,
                        depends_on: (),
                        reuse_waits: (),
                        operation: PlanningFetchOperation::from_anonymous_operation(
                            parse_document("{ from_a }"),
                        )
                        .operation,
                        custom_scalar_paths: None,
                        requires: None,
                        input_rewrites: None,
                        output_rewrites: None,
                        variable_usages: None,
                        operation_kind: None,
                        entity_reuse: None,
                        response_cache: Default::default(),
                    })),
                    PlanNode::Fetch(Box::new(FetchNode {
                        id: FetchId(2),
                        planner_requires: (),
                        service_name: "subgraph_b".to_string(),
                        context: None,
                        run_if: None,
                        defer: None,
                        depends_on: (),
                        reuse_waits: (),
                        operation: PlanningFetchOperation::from_anonymous_operation(
                            parse_document("{ from_b }"),
                        )
                        .operation,
                        custom_scalar_paths: None,
                        requires: None,
                        input_rewrites: None,
                        output_rewrites: None,
                        variable_usages: None,
                        operation_kind: None,
                        entity_reuse: None,
                        response_cache: Default::default(),
                    })),
                ],
            })),
            PlanSchedule::from_dependencies(2, Vec::new()),
        );
        executor.execute_plan(&mut exec_ctx, &plan).await;
        mock_a.assert();
        mock_b.assert();

        let from_a_value = receiver
            .recv()
            .expect("Failed to receive from_a value through channel");
        assert_eq!(from_a_value, "value_a");
    }
}

#[cfg(test)]
mod defer_schedule_tests {
    use crate::query_planner::planner::plan_nodes::defer::part_of_fetch;
    use crate::query_planner::planner::plan_nodes::dependencies::plan_fetches;
    use crate::query_planner::planner::plan_nodes::PlanNode;
    use crate::query_planner::tests::testkit::{
        plan_with_defer, read_supergraph, read_supergraph_state,
    };
    use crate::query_planner::utils::parsing::parse_operation;

    fn service(node: &PlanNode) -> &str {
        match node {
            PlanNode::Fetch(fetch) => &fetch.service_name,
            PlanNode::Flatten(flatten) => service(&flatten.node),
            _ => "?",
        }
    }

    /// Each fetch as `service/how many deferred parts deep`, with the fetches it waits for.
    fn schedule(query: &str) -> Vec<(String, Vec<String>)> {
        schedule_in("fixture/products-example.supergraph.graphql", query)
    }

    fn schedule_in(fixture: &str, query: &str) -> Vec<(String, Vec<String>)> {
        let (plan, deferred) = plan_with_defer(
            &read_supergraph(fixture),
            parse_operation(query),
            Default::default(),
            Default::default(),
        )
        .unwrap();
        let plan = plan.into_executable(&read_supergraph_state(fixture));
        let parts = deferred.unwrap().layout.parts;
        let fetches = plan_fetches(plan.node().unwrap());
        let name = |node: &PlanNode| {
            // how many deferred parts deep the fetch is, 0 for the primary part
            let level =
                std::iter::successors(part_of_fetch(node), |id| parts[id.index()].parent).count();
            format!("{}/{level}", service(node))
        };
        let schedule = plan.schedule();
        let mut waits_for = vec![Vec::new(); fetches.len()];
        for index in 0..fetches.len() {
            for &dependent in schedule.dependents(index) {
                waits_for[dependent as usize].push(name(fetches[index]));
            }
        }
        fetches
            .iter()
            .map(|node| name(node))
            .zip(waits_for)
            .collect()
    }

    /// What `fetch` waits for in `schedule`.
    fn waits(schedule: &[(String, Vec<String>)], fetch: &str) -> Vec<String> {
        let found: Vec<_> = schedule.iter().filter(|(name, _)| name == fetch).collect();
        assert_eq!(found.len(), 1, "one {fetch} in {schedule:?}");
        found[0].1.clone()
    }

    #[test]
    fn deferred_fetches_wait_only_for_their_inputs() {
        let schedule = schedule(
            r#"{
              topProducts {
                upc
                ... @defer(label: "reviews") {
                  reviews { body author { id ... @defer(label: "author") { name } } }
                }
              }
            }"#,
        );
        assert_eq!(waits(&schedule, "products/0"), Vec::<String>::new());
        assert_eq!(waits(&schedule, "reviews/1"), ["products/0"]);
        // the authors come from the reviews, the products are already in by then
        assert_eq!(waits(&schedule, "accounts/2"), ["reviews/1"]);
    }

    #[test]
    fn deferred_fetches_do_not_wait_for_primary_fetches_they_do_not_read() {
        // `inStock` waits only for the products. The deferred authors are of the primary part's
        // reviews, `reviews` isn't called again, so they wait for that call
        let schedule = schedule(
            r#"{
              topProducts {
                upc
                reviews { author { id } }
                ... @defer { inStock reviews { author { name } } }
              }
            }"#,
        );
        assert_eq!(waits(&schedule, "reviews/0"), ["products/0"]);
        assert_eq!(waits(&schedule, "inventory/1"), ["products/0"]);
        assert_eq!(waits(&schedule, "accounts/1"), ["reviews/0"]);
        assert!(
            !schedule.iter().any(|(name, _)| name == "reviews/1"),
            "{schedule:?}"
        );
    }

    #[test]
    fn deferred_root_fields_start_right_away() {
        let schedule = schedule(r#"{ topProducts { upc } ... @defer { me { id name } } }"#);
        assert!(
            schedule.iter().all(|(_, deps)| deps.is_empty()),
            "{schedule:?}"
        );
        assert!(schedule.iter().any(|(name, _)| name == "accounts/1"));
    }

    #[test]
    fn a_mutation_field_waits_for_the_one_before_it() {
        // the planner has `update2` wait for the last fetch of `update1`, the deferred one, but
        // the primary part can't wait for deferred work, so it waits for what that one waits for
        let schedule = schedule_in(
            "src/query_planner/tests/fixtures/defer_plans/defer_on_mutation_on_different_subgraphs.graphql",
            r#"mutation {
              update1 { v0 ... @defer { v1 } }
              update2 { v1 ... @defer { v0 v2 } }
            }"#,
        );
        let primary: Vec<_> = schedule
            .iter()
            .filter(|(name, _)| name.ends_with("/0"))
            .collect();
        let update1 = &primary[0];
        let update2 = &primary[1];
        assert_eq!(
            update1,
            &&("Subgraph1/0".to_string(), vec![]),
            "{schedule:?}"
        );
        assert_eq!(update2.0, "Subgraph2/0", "{schedule:?}");
        assert_eq!(update2.1, ["Subgraph1/0"], "{schedule:?}");
    }

    #[test]
    fn fetches_after_deferred_root_fields_wait_only_for_them() {
        // a root field only the deferred part asks for gets a root fetch of its own
        let own = schedule(r#"{ me { id } ... @defer { topProducts { inStock } } }"#);
        assert_eq!(waits(&own, "products/1"), Vec::<String>::new());
        assert_eq!(waits(&own, "inventory/1"), ["products/1"]);
        // one the primary part asks for too isn't run again, the deferred part reads the primary
        // part's objects
        let schedule = schedule(
            r#"{
              me { id }
              topProducts { upc }
              ... @defer { me { reviews { body } } topProducts { inStock } }
            }"#,
        );
        assert_eq!(waits(&schedule, "reviews/1"), ["accounts/0"]);
        assert_eq!(waits(&schedule, "inventory/1"), ["products/0"]);
        assert!(
            !schedule
                .iter()
                .any(|(name, _)| name == "accounts/1" || name == "products/1"),
            "{schedule:?}"
        );
    }
}
