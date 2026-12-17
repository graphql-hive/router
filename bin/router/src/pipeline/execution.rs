use std::sync::Arc;

use http::HeaderName;
use tracing::Instrument;

use crate::executor::execution::client_request_details::ClientRequestDetails;
use crate::executor::execution::demand_control::DemandControlExecutionContext;
use crate::executor::execution::error_masking::ErrorMaskingRuntime;
use crate::executor::execution::plan::{
    defer_query_plan, run_query_plan, subscribe_query_plan, subscription_request,
    CoerceVariablesPayload, DeferRun, Executed, PlanExecutionOutput, QueryPlanExecutionResult,
    RunOptions, SubscriptionRun,
};
use crate::executor::execution::plan::{record_found_errors, with_query_plan, OperationRun};
use crate::executor::executors::common::ConnectionFingerprint;
use crate::executor::headers::cache_control;
use crate::executor::headers::response::{ResponseHeaderAggregator, ResponseHeaderSink};
use crate::executor::hooks::on_execute::{
    DemandControlCost, DemandControlEstimatedCost, OnExecuteEndHookPayload, OnExecuteEndHookResult,
    OnExecuteResponse, OnExecuteStartHookPayload,
};
use crate::executor::hooks::on_graphql_error::handle_graphql_errors_with_plugins;
use crate::executor::introspection::resolve::{
    resolve_introspection, subgraph_root_keys, IntrospectionContext,
};
use crate::executor::operation_filter::PathSegment;
use crate::executor::operation_view::{OperationType, OperationView};
use crate::executor::plugin_context::{OwnedPluginRequestState, PluginRequestState};
use crate::executor::plugin_trait::{EndControlFlow, StartControlFlow};
use crate::executor::plugins::hooks;
use crate::executor::projection::defer::IncrementalFormat;
use crate::executor::projection::response::Patch;
use crate::executor::response::graphql_error::GraphQLError;
use crate::executor::response_data::ResponseData;
use crate::pipeline::error::{ClientPipelineError, PipelineError};
use crate::pipeline::normalize::GraphQLNormalizationPayload;
use crate::pipeline::trie::Trie;
use crate::schema_state::SelectedSupergraph;
use crate::shared_state::RouterSharedState;
use crate::telemetry::traces::spans::graphql::{GraphQLExecuteSpan, GraphQLOperationSpan};
use std::collections::HashMap;

pub static EXPOSE_QUERY_PLAN_HEADER: HeaderName = HeaderName::from_static("hive-expose-query-plan");

pub struct PlannedRequest<'req> {
    pub program: Arc<crate::fast_exec::ExecutionProgram>,
    pub variable_payload: Arc<CoerceVariablesPayload>,
    pub client_request_details: Arc<ClientRequestDetails<'req>>,
    pub connection_fingerprint: Option<ConnectionFingerprint>,
    /// The plan the client asked to see, see `EXPOSE_QUERY_PLAN_HEADER`
    pub exposed_plan: Option<ExposedPlan>,
    pub plugin_req_state: Option<PluginRequestState<'req>>,
    /// For the plugins' `on_execute`
    pub client_operation: ClientOperation,
    /// What plugins took out of the operation: written as null, with their errors
    pub rejected: Option<(Vec<Vec<RejectedPathSegment>>, Vec<GraphQLError>)>,
    /// The estimate, the limits and how to count the actual cost, when demand control is on
    pub demand_control: Option<Arc<DemandControlExecutionContext>>,
    pub defer: DeferDelivery,
    /// The root fields the router answers itself (introspection), see `introspection_body`
    pub introspection_data: Option<bytes::Bytes>,
}

/// How the parts of an operation with `@defer` go out
#[derive(Clone, Copy)]
pub enum DeferDelivery {
    /// no `@defer` in the operation (or turned off): a regular response
    Disabled,
    /// the transport can't carry parts: refused once something is really deferred
    Unsupported,
    Supported {
        format: IncrementalFormat,
        /// when the request times out, for the parts sent after the handler is done
        deadline: Option<std::time::Instant>,
    },
}

/// A segment of a rejected path, owned: a response key, or a fragment's type condition
pub enum RejectedPathSegment {
    Field(String),
    Fragment(String),
}

impl From<&PathSegment<'_>> for RejectedPathSegment {
    fn from(segment: &PathSegment<'_>) -> Self {
        match segment {
            PathSegment::Field(key) => Self::Field(key.to_string()),
            PathSegment::Fragment(name) => Self::Fragment(name.to_string()),
        }
    }
}

pub enum ExposeQueryPlanMode {
    Yes,
    No,
    DryRun,
}

/// A plan for `extensions.queryPlan`, as JSON
pub struct ExposedPlan {
    /// Only the plan, the operation doesn't run
    pub dry_run: bool,
    pub json: Vec<u8>,
}

/// What the client asked for with `EXPOSE_QUERY_PLAN_HEADER`, when plans can be shown
pub fn expose_mode(
    app_state: &RouterSharedState,
    client_request: &ClientRequestDetails<'_>,
) -> ExposeQueryPlanMode {
    if !app_state.router_config.query_planner.allow_expose {
        return ExposeQueryPlanMode::No;
    }
    let Some(value) = client_request.headers.get(&EXPOSE_QUERY_PLAN_HEADER) else {
        return ExposeQueryPlanMode::No;
    };
    match value.to_str().unwrap_or_default().trim() {
        "true" => ExposeQueryPlanMode::Yes,
        "dry-run" => ExposeQueryPlanMode::DryRun,
        _ => ExposeQueryPlanMode::No,
    }
}

#[inline]
pub async fn execute_plan<'exec>(
    supergraph: &SelectedSupergraph,
    app_state: &Arc<RouterSharedState>,
    mut planned_request: PlannedRequest<'exec>,
    span: GraphQLOperationSpan,
    response_header_sink: ResponseHeaderSink,
) -> Result<QueryPlanExecutionResult, PipelineError> {
    let execute_span = GraphQLExecuteSpan::new();
    // taken before the run starts, so a waiting operation holds none of its state. A program
    // that calls no subgraph (`__typename`, introspection) or a dry run is cheap and would only
    // teach the limiter a baseline no subgraph call can match.
    let dry_run = planned_request
        .exposed_plan
        .as_ref()
        .is_some_and(|p| p.dry_run);
    let permit = match &app_state.execution_limiter {
        Some(limiter) if !dry_run && !planned_request.program.requests.is_empty() => Some(
            limiter
                .acquire()
                .instrument(execute_span.span.clone())
                .await
                .map_err(|rejected| {
                    PipelineError::from(ClientPipelineError::Overloaded {
                        status: rejected.status,
                        response_headers: vec![(
                            http::header::RETRY_AFTER,
                            http::HeaderValue::from(rejected.retry_after),
                        )],
                    })
                })?,
        ),
        _ => None,
    };
    // boxed, so the handler future doesn't carry the run's state while it waits for a permit
    let result = Box::pin(
        async {
            let query_plan = planned_request.exposed_plan.as_ref().map(|p| &p.json[..]);
            if let Some(plan) = planned_request.exposed_plan.as_ref().filter(|p| p.dry_run) {
                let mut body = b"{\"extensions\":{\"queryPlan\":".to_vec();
                body.extend_from_slice(&plan.json);
                body.extend_from_slice(b"}}");
                return Ok(QueryPlanExecutionResult::Single(PlanExecutionOutput {
                    body,
                    ..Default::default()
                }));
            }
            // the claims every subgraph request carries in `extensions`, as JSON members
            let jwt = &app_state.router_config.jwt;
            let request_extensions = if jwt.is_jwt_extensions_forwarding_enabled() {
                let forward = &jwt.forward_claims_to_upstream_extensions;
                planned_request
                    .client_request_details
                    .jwt
                    .build_forwarding_plan(&forward.field_name, forward.include_claims.as_deref())?
                    .map(|plan| {
                        let mut members = Vec::new();
                        crate::fast_exec::program::json_string(
                            &mut members,
                            &plan.extension_field_name,
                        );
                        members.push(b':');
                        sonic_rs::to_writer(&mut members, &plan.extension_field_value)
                            .expect("claims are JSON values");
                        members
                    })
            } else {
                None
            };
            let fast = &supergraph.snapshot.schemas().fast_planner;

            // the coerced values, defaults included
            let variables = match &planned_request.variable_payload.variables_map {
                Some(map) => sonic_rs::to_vec(map).unwrap_or_default(),
                None => Vec::new(),
            };
            // plugins don't see subscriptions yet. One whose request doesn't run (its root field
            // skipped) has nothing to subscribe to: it's answered once, like a query.
            let subscription = (planned_request.client_request_details.operation.kind
                == "subscription")
                .then(|| subscription_request(&planned_request.program, fast.schema(), &variables))
                .flatten();
            if let Some(request) = subscription {
                let (rejected, rejected_errors) =
                    planned_request.rejected.take().unwrap_or_default();
                let masking = supergraph.runtime.error_masking.clone();
                let errors = rejected_errors
                    .clone()
                    .into_iter()
                    .map(|mut error| {
                        if let Some(masking) = masking.as_ref().as_ref() {
                            masking.apply(&mut error);
                        }
                        error
                    })
                    .collect();
                let sink = response_header_sink.clone();
                let finish =
                    move |mut executed: Executed<'_, '_>,
                          trie: Option<&Trie<'_>>,
                          record: &mut dyn FnMut(&[GraphQLError])| {
                        let masking = masking.as_ref().as_ref();
                        prepend_errors(&mut executed.run, &rejected_errors, masking);
                        executed.finish(trie, None, &sink, record).body
                    };
                let sub = SubscriptionRun {
                    program: planned_request.program.clone(),
                    supergraph: supergraph.clone(),
                    shared_state: app_state.clone(),
                    variables,
                    connection_fingerprint: planned_request.connection_fingerprint,
                    request_extensions,
                    request,
                    finish,
                    rejected,
                    errors,
                    operation_span: GraphQLOperationSpan {
                        span: span.span.clone(),
                    },
                    demand_control: planned_request.demand_control.clone(),
                    variable_payload: planned_request.variable_payload.clone(),
                };
                let output =
                    subscribe_query_plan(sub, &planned_request.client_request_details).await?;
                return Ok(QueryPlanExecutionResult::Stream(output));
            }
            // with every fragment's `if:` false nothing is deferred, it's a regular response
            let program = &planned_request.program;
            let value = |v: u16| {
                let var = &program.vars[v as usize];
                match planned_request.variable_payload.variable(&var.name) {
                    Some(value) => sonic_rs::JsonValueTrait::as_bool(value),
                    None => var.default_bool,
                }
            };
            // a fragment is deferred unless its `if:` is false, and in the response when a place
            // it's written at is (`@skip`/`@include`)
            let deferred = !matches!(planned_request.defer, DeferDelivery::Disabled)
                && program.blocks.iter().any(|b| {
                    b.deferred(value)
                        && b.conds.iter().any(|&c| {
                            program.conds[c as usize].iter().all(|&(v, want)| {
                                v >= crate::fast_exec::program::DEFER_ATOM
                                    || value(v).unwrap_or(false) == want
                            })
                        })
                });
            if deferred {
                let DeferDelivery::Supported { format, deadline } = planned_request.defer else {
                    return Err(ClientPipelineError::DeferTransportNotSupported.into());
                };
                let plugins =
                    planned_request
                        .plugin_req_state
                        .as_ref()
                        .map(|state| DeferredHookContext {
                            state: state.into(),
                            operation: planned_request.client_operation.clone(),
                            variables: planned_request.variable_payload.clone(),
                            estimate: planned_request.demand_control.as_deref().map(|dc| {
                                DemandControlEstimatedCost {
                                    estimated: dc.evaluation.estimated_cost,
                                    max: dc.operation.operation_max_cost,
                                }
                            }),
                        });
                let (rejected_paths, rejected_errors) =
                    planned_request.rejected.take().unwrap_or_default();
                let d = DeferRun {
                    program: program.clone(),
                    supergraph: supergraph.clone(),
                    shared_state: app_state.clone(),
                    variables,
                    connection_fingerprint: planned_request.connection_fingerprint,
                    request_extensions,
                    query_plan: query_plan.map(<[u8]>::to_vec),
                    format,
                    deadline,
                    response_header_sink: response_header_sink.clone(),
                    plugins,
                    operation_span: GraphQLOperationSpan {
                        span: span.span.clone(),
                    },
                    demand_control: planned_request.demand_control.clone(),
                    variable_payload: planned_request.variable_payload.clone(),
                    local: planned_request.introspection_data.clone(),
                    rejected: rejected_paths,
                    // masked as they go out, after the telemetry and the plugins' hooks
                    errors: rejected_errors,
                };
                let output = defer_query_plan(d, &planned_request.client_request_details).await?;
                return Ok(QueryPlanExecutionResult::Parts(output));
            }
            let plugins = match &planned_request.plugin_req_state {
                Some(state) => {
                    let start = start_payload(
                        state,
                        &planned_request.client_operation,
                        &planned_request.variable_payload,
                        supergraph,
                        planned_request.demand_control.as_deref().map(|dc| {
                            DemandControlEstimatedCost {
                                estimated: dc.evaluation.estimated_cost,
                                max: dc.operation.operation_max_cost,
                            }
                        }),
                        planned_request
                            .rejected
                            .as_ref()
                            .map(|(_, errors)| errors.clone())
                            .unwrap_or_default(),
                    );
                    match run_start_hooks(state, start).await {
                        Ok(started) => Some(started),
                        Err(response) => {
                            let output = on_execute_output(*response, &response_header_sink);
                            return Ok(QueryPlanExecutionResult::Single(output));
                        }
                    }
                }
                None => None,
            };

            let rejected = planned_request
                .rejected
                .as_ref()
                .map(|(paths, _)| Trie::from_paths(&borrow_rejected_paths(paths)));
            let executed = run_query_plan(
                &planned_request.program,
                fast,
                &variables,
                supergraph,
                app_state,
                &planned_request.client_request_details,
                RunOptions {
                    connection_fingerprint: planned_request.connection_fingerprint,
                    query_plan,
                    request_extensions: request_extensions.as_deref(),
                    plugin_req_state: planned_request.plugin_req_state.as_ref(),
                    demand_control: planned_request
                        .demand_control
                        .as_deref()
                        .map(|dc| (dc, &planned_request.variable_payload.variables_map)),
                    dedupe: plugins
                        .as_ref()
                        .map_or(!planned_request.program.mutation, |(start, _)| {
                            start.dedupe_subgraph_requests
                        }),
                    errors_before: match &plugins {
                        Some((start, _)) => !start.errors.is_empty(),
                        None => planned_request
                            .rejected
                            .as_ref()
                            .is_some_and(|(_, errors)| !errors.is_empty()),
                    },
                    local: planned_request.introspection_data.clone(),
                    rejected: rejected.as_ref(),
                    ..Default::default()
                },
            )
            .await?;
            let mut executed = executed;
            let cost = planned_request.demand_control.as_deref().map(|dc| {
                let variables = &planned_request.variable_payload.variables_map;
                let actual = executed.actual_cost(dc, variables, rejected.as_ref());
                let name = planned_request.client_request_details.operation.name;
                let max = dc.operation.operation_max_cost;
                dc.apply_expose_headers(&mut executed.response_headers, actual);
                dc.report_telemetry(actual, name, &span);
                DemandControlCost {
                    estimated: dc.evaluation.estimated_cost,
                    max,
                    actual,
                }
            });
            let masking = supergraph.runtime.error_masking.as_ref().as_ref();
            // the run's errors as it found them, before the hooks and masking, with the
            // filters' ones
            // called for the run's errors, then for the ones writing the response found: the
            // span's count is of both
            let recorded = std::cell::Cell::new(0);
            let record = |errors: &[GraphQLError]| {
                if errors.is_empty() {
                    return;
                }
                let recorder = app_state
                    .telemetry_context
                    .metrics
                    .graphql
                    .error_recorder(Some(supergraph.snapshot.name.clone()));
                let mut total = recorded.get();
                record_found_errors(&span, recorder.as_ref(), errors, &mut total);
                recorded.set(total);
            };
            let output = match (plugins, &planned_request.plugin_req_state) {
                (Some((start, callbacks)), Some(state)) => finish_with_plugins(
                    executed,
                    // the filters' errors, as the start hooks left them
                    start.errors,
                    start.extensions,
                    callbacks,
                    cost,
                    state,
                    masking,
                    rejected.as_ref(),
                    &response_header_sink,
                    record,
                    query_plan,
                ),
                _ => {
                    let mut errors = planned_request
                        .rejected
                        .as_ref()
                        .map(|(_, errors)| errors.clone())
                        .unwrap_or_default();
                    if !executed.run.buffers.errors.is_empty() || !errors.is_empty() {
                        errors.extend(run_errors(&executed.run));
                        record(&errors);
                        if let Some(masking) = masking {
                            errors.iter_mut().for_each(|error| masking.apply(error));
                        }
                        set_run_errors(&mut executed.run, &errors);
                    }
                    executed.finish(rejected.as_ref(), None, &response_header_sink, record)
                }
            };
            Ok(QueryPlanExecutionResult::Single(output))
        }
        .instrument(execute_span.span),
    )
    .await;
    // the run finished, so it's timed; a run cut short drops the permit untimed
    if let Some(permit) = permit {
        permit.finish();
    }
    result
}

pub(crate) fn start_payload<'exec>(
    state: &'exec PluginRequestState<'exec>,
    operation: &'exec ClientOperation,
    variables: &'exec CoerceVariablesPayload,
    supergraph: &'exec SelectedSupergraph,
    demand_control_estimate: Option<DemandControlEstimatedCost>,
    // what authorization and the plugins' filters left out: plugins may read or drop them
    errors: Vec<GraphQLError>,
) -> OnExecuteStartHookPayload<'exec> {
    let operation = operation.view(
        &supergraph.snapshot.schemas().metadata,
        &variables.variables_map,
    );
    OnExecuteStartHookPayload {
        router_http_request: &state.router_http_request,
        context: &state.context,
        request_context: state.request_context.for_plugin::<hooks::OnExecute>(),
        operation,
        errors,
        extensions: HashMap::new(),
        variable_values: &variables.variables_map,
        dedupe_subgraph_requests: operation.operation_type() == OperationType::Query,
        demand_control_estimate,
    }
}

/// The operation as the client sent it, for what plugins read of it (see `OperationView`):
/// the router's parse of the client's text, kept when plugins are registered
#[derive(Clone)]
pub struct ClientOperation {
    pub parsed: Arc<crate::query_planner::planner::doc::Parsed>,
    pub name: Option<String>,
}

impl ClientOperation {
    pub(crate) fn view<'a>(
        &'a self,
        schema: &'a crate::executor::introspection::schema::SchemaMetadata,
        variables: &'a Option<HashMap<String, sonic_rs::Value>>,
    ) -> OperationView<'a> {
        OperationView::parsed(
            self.parsed.doc(),
            self.name.as_deref(),
            schema,
            variables.as_ref(),
            true,
        )
        .unwrap_or_else(|| OperationView::empty(schema))
    }
}

/// An end callback a plugin's `on_execute` left.
pub(crate) type OnExecuteEndCallback<'exec> =
    Box<dyn FnOnce(OnExecuteEndHookPayload<'exec>) -> OnExecuteEndHookResult<'exec> + Send + 'exec>;

/// Runs every plugin's `on_execute`, in order. Gives back the payload as the last one left it
/// and the end callbacks they registered, or the response a plugin answered with.
pub(crate) async fn run_start_hooks<'exec>(
    state: &'exec PluginRequestState<'exec>,
    mut payload: OnExecuteStartHookPayload<'exec>,
) -> Result<
    (
        OnExecuteStartHookPayload<'exec>,
        Vec<OnExecuteEndCallback<'exec>>,
    ),
    Box<OnExecuteResponse>,
> {
    let mut on_end_callbacks = Vec::new();
    for plugin in state.plugins.iter() {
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

/// The response a plugin answered with
pub(crate) fn on_execute_output(
    response: OnExecuteResponse,
    response_header_sink: &ResponseHeaderSink,
) -> PlanExecutionOutput {
    match response {
        OnExecuteResponse::Output(response) => response,
        OnExecuteResponse::EarlyResponse(response) => {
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
    }
}

/// What the plugins of an operation with `@defer` need, owned by its stream
pub(crate) struct DeferredHookContext {
    pub(crate) state: OwnedPluginRequestState,
    pub(crate) operation: ClientOperation,
    pub(crate) variables: Arc<CoerceVariablesPayload>,
    pub(crate) estimate: Option<DemandControlEstimatedCost>,
}

/// The end hooks of an operation with `@defer`, once, before its primary part. They get its
/// data (the primary part's, from the run), its errors, and its extensions with the start
/// hooks'. What they change in the data goes out in that part, later parts follow it.
/// Gives back the errors and extensions to write and the status, or a plugin's response.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_deferred_end_hooks<'exec>(
    state: &'exec PluginRequestState<'exec>,
    callbacks: Vec<OnExecuteEndCallback<'exec>>,
    mut extensions: HashMap<String, sonic_rs::Value>,
    masking: Option<&ErrorMaskingRuntime>,
    run: &mut OperationRun<'exec, 'exec>,
    rejected: Option<&'exec Trie<'exec>>,
    errors: Vec<GraphQLError>,
    members: &[u8],
    has_next: bool,
    headers: &mut ResponseHeaderAggregator,
    sink: &ResponseHeaderSink,
    demand_control_cost: Option<DemandControlCost>,
    query_plan: Option<&[u8]>,
) -> Result<DeferredHookOutput, PlanExecutionOutput> {
    merge_members(&mut extensions, members);
    let mut errors = errors;
    let mut patches = None;
    if !callbacks.is_empty() {
        // plugins get the run itself, an empty one stands in until they give it back
        let taken = std::mem::replace(run, run.empty_placeholder());
        let EndHooksRun {
            run: taken,
            outcome,
        } = run_end_hooks(
            callbacks,
            state,
            taken,
            rejected,
            errors,
            extensions,
            demand_control_cost,
            std::mem::take(headers),
            has_next,
            sink,
        );
        *run = taken;
        let done = outcome?;
        *headers = done.headers;
        errors = done.errors;
        extensions = done.extensions;
        patches = done.patches;
    }
    let (errors, status) = plugin_errors(state, masking, errors);
    Ok(DeferredHookOutput {
        errors,
        extension_members_json: members_with_plan(extensions, query_plan),
        status,
        patches,
    })
}

/// The end hooks' run: the run always comes back, whatever they did with the operation
struct EndHooksRun<'exec> {
    run: OperationRun<'exec, 'exec>,
    outcome: Result<EndHooksDone, PlanExecutionOutput>,
}

/// What the end hooks left: the errors (theirs and the data's), extensions, headers, and what
/// they changed in the data
struct EndHooksDone {
    errors: Vec<GraphQLError>,
    extensions: HashMap<String, sonic_rs::Value>,
    headers: ResponseHeaderAggregator,
    patches: Option<Patch>,
}

/// Runs the end hooks over the run's data. The run comes back either way, with what they left,
/// or with the response one of them ended the operation with (its headers in `sink`).
#[allow(clippy::too_many_arguments)]
fn run_end_hooks<'exec>(
    callbacks: Vec<OnExecuteEndCallback<'exec>>,
    state: &'exec PluginRequestState<'exec>,
    run: OperationRun<'exec, 'exec>,
    rejected: Option<&'exec Trie<'exec>>,
    errors: Vec<GraphQLError>,
    extensions: HashMap<String, sonic_rs::Value>,
    cost: Option<DemandControlCost>,
    headers: ResponseHeaderAggregator,
    has_next: bool,
    sink: &ResponseHeaderSink,
) -> EndHooksRun<'exec> {
    let size = run.arena.bodies.iter().map(|b| b.len()).sum();
    let mut payload = OnExecuteEndHookPayload {
        data: ResponseData::new(run, rejected),
        errors,
        extensions,
        request_context: state.request_context.for_plugin::<hooks::OnExecute>(),
        response_size_estimate: size,
        demand_control_cost: cost,
        response_headers: headers,
        has_next,
    };
    let mut early = None;
    for callback in callbacks {
        let result = callback(payload);
        payload = result.payload;
        // errors a plugin set with a null go in the list the next one reads
        let data_errors = payload.data.take_errors();
        payload.errors.extend(data_errors);
        if let EndControlFlow::EndWithResponse(response) = result.control_flow {
            early = Some(response);
            break;
        }
    }
    let (run, patches, data_errors) = payload.data.into_parts();
    if let Some(response) = early {
        // an early response's own headers replace these when it has any
        sink.store(payload.response_headers);
        let outcome = Err(on_execute_output(response, sink));
        return EndHooksRun { run, outcome };
    }
    let mut errors = payload.errors;
    errors.extend(data_errors);
    let done = EndHooksDone {
        errors,
        extensions: payload.extensions,
        headers: payload.response_headers,
        patches,
    };
    EndHooksRun {
        run,
        outcome: Ok(done),
    }
}

/// Adds `extensions` members written as JSON (`"a":1,"b":2` inside braces) to `to`. A key
/// already in `to` stays: what the router or a plugin set wins over a subgraph's
fn merge_members(to: &mut HashMap<String, sonic_rs::Value>, members: &[u8]) {
    if members.is_empty() {
        return;
    }
    let written: HashMap<String, sonic_rs::Value> =
        sonic_rs::from_slice(members).unwrap_or_default();
    for (k, v) in written {
        to.entry(k).or_insert(v);
    }
}

#[cfg(test)]
mod merge_members_tests {
    use super::*;

    #[test]
    fn keys_already_set_win() {
        let mut to = HashMap::new();
        to.insert("a".to_string(), sonic_rs::json!("plugin"));
        merge_members(&mut to, br#"{"a":"subgraph","b":2}"#);
        assert_eq!(to["a"], sonic_rs::json!("plugin"));
        assert_eq!(to["b"], sonic_rs::json!(2));
    }
}

/// `extensions` as the writer writes them, nothing when empty
fn members_json(extensions: &HashMap<String, sonic_rs::Value>) -> Vec<u8> {
    if extensions.is_empty() {
        return Vec::new();
    }
    sonic_rs::to_vec(extensions).unwrap_or_default()
}

/// `extensions` as the writer writes them, the exposed plan put in last: a hook can't drop it
/// or swap in its own `queryPlan`
fn members_with_plan(
    mut extensions: HashMap<String, sonic_rs::Value>,
    query_plan: Option<&[u8]>,
) -> Vec<u8> {
    let Some(plan) = query_plan else {
        return members_json(&extensions);
    };
    extensions.remove("queryPlan");
    let mut members = members_json(&extensions);
    with_query_plan(&mut members, plan);
    members
}

/// What `run_deferred_end_hooks` gives back for the primary part
pub(crate) struct DeferredHookOutput {
    pub(crate) errors: Vec<GraphQLError>,
    /// `extensions` members, as JSON
    pub(crate) extension_members_json: Vec<u8>,
    pub(crate) status: http::StatusCode,
    /// What plugins changed in the data
    pub(crate) patches: Option<Patch>,
}

/// Rejected paths as the trie takes them
pub(crate) fn borrow_rejected_paths(
    paths: &[Vec<RejectedPathSegment>],
) -> Vec<Vec<PathSegment<'_>>> {
    paths
        .iter()
        .map(|path| {
            path.iter()
                .map(|segment| match segment {
                    RejectedPathSegment::Field(key) => PathSegment::Field(key),
                    RejectedPathSegment::Fragment(name) => PathSegment::Fragment(name),
                })
                .collect()
        })
        .collect()
}

/// `errors` before the run's own, masked as configured
fn prepend_errors(
    run: &mut crate::executor::execution::plan::OperationRun<'_, '_>,
    errors: &[GraphQLError],
    masking: Option<&ErrorMaskingRuntime>,
) {
    if errors.is_empty() {
        return;
    }
    let mut out = Vec::new();
    for error in errors {
        let mut error = error.clone();
        if let Some(masking) = masking {
            masking.apply(&mut error);
        }
        if !out.is_empty() {
            out.push(b',');
        }
        let _ = sonic_rs::to_writer(&mut out, &error);
    }
    if !run.buffers.errors.is_empty() {
        out.push(b',');
        out.extend_from_slice(&run.buffers.errors);
    }
    run.buffers.errors = out;
    run.buffers.error_count += errors.len();
}

/// The run's errors and extensions go to the plugins with the start hooks' ones, the end hooks
/// read and change the data in place, `on_graphql_error` sees the errors, then they're masked
/// and the response is written with the plugins' changes.
#[allow(clippy::too_many_arguments)]
fn finish_with_plugins<'exec>(
    mut executed: Executed<'exec, 'exec>,
    mut errors: Vec<GraphQLError>,
    mut extensions: HashMap<String, sonic_rs::Value>,
    callbacks: Vec<OnExecuteEndCallback<'exec>>,
    cost: Option<DemandControlCost>,
    state: &'exec PluginRequestState<'exec>,
    masking: Option<&ErrorMaskingRuntime>,
    rejected: Option<&'exec Trie<'exec>>,
    response_header_sink: &ResponseHeaderSink,
    record: impl Fn(&[GraphQLError]),
    query_plan: Option<&[u8]>,
) -> PlanExecutionOutput {
    errors.extend(run_errors(&executed.run));
    record(&errors);
    merge_members(&mut extensions, &executed.extensions);
    let mutation = executed.run.program.mutation;
    executed.finalize_headers(!errors.is_empty());
    let mut response_headers = std::mem::take(&mut executed.response_headers);
    let mut patches = None;

    if !callbacks.is_empty() {
        let EndHooksRun { run, outcome } = run_end_hooks(
            callbacks,
            state,
            executed.run,
            rejected,
            errors,
            extensions,
            cost,
            response_headers,
            false,
            response_header_sink,
        );
        let done = match outcome {
            Ok(done) => done,
            Err(early) => return early,
        };
        executed.run = run;
        patches = done.patches;
        errors = done.errors;
        extensions = done.extensions;
        response_headers = done.headers;
        // plugins can make the policy stricter, never cacheable for mutations or errors
        if mutation || !errors.is_empty() {
            cache_control::finalize(&mut response_headers, true, 0);
        }
    }
    executed.response_headers = response_headers;

    let (errors, status_code) = plugin_errors(state, masking, errors);
    // the errors and extensions as the writer writes them
    set_run_errors(&mut executed.run, &errors);
    executed.extensions = members_with_plan(extensions, query_plan);
    let mut output = executed.finish(rejected, patches.as_ref(), response_header_sink, &record);
    output.status_code = status_code;
    output
}

/// The errors the run collected (comma-separated JSON objects), parsed
pub(crate) fn run_errors(run: &OperationRun<'_, '_>) -> Vec<GraphQLError> {
    if run.buffers.errors.is_empty() {
        return Vec::new();
    }
    let mut list = Vec::with_capacity(run.buffers.errors.len() + 2);
    list.push(b'[');
    list.extend_from_slice(&run.buffers.errors);
    list.push(b']');
    sonic_rs::from_slice(&list).unwrap_or_default()
}

/// The errors the writer writes
pub(crate) fn set_run_errors(run: &mut OperationRun<'_, '_>, errors: &[GraphQLError]) {
    let s = &mut run.buffers;
    s.errors.clear();
    for (i, error) in errors.iter().enumerate() {
        if i > 0 {
            s.errors.push(b',');
        }
        let _ = sonic_rs::to_writer(&mut s.errors, error);
    }
    s.error_count = errors.len();
}

/// `on_graphql_error`, then masking
pub(crate) fn plugin_errors(
    state: &PluginRequestState<'_>,
    masking: Option<&ErrorMaskingRuntime>,
    mut errors: Vec<GraphQLError>,
) -> (Vec<GraphQLError>, http::StatusCode) {
    let mut status_code = http::StatusCode::OK;
    if !errors.is_empty() {
        (errors, status_code) = handle_graphql_errors_with_plugins(
            state.plugins.as_ref(),
            state.context.as_ref(),
            &state.request_context,
            errors,
            status_code,
        );
    }
    if let Some(masking) = masking {
        errors.iter_mut().for_each(|error| masking.apply(error));
    }
    (errors, status_code)
}

/// The root's introspection fields, resolved from the consumer schema, as a body
/// `OperationRun::answer_root` takes: `{"data":{…}}` with only those keys
pub(crate) fn introspection_body(
    payload: &GraphQLNormalizationPayload,
    supergraph: &SelectedSupergraph,
    variables: Arc<CoerceVariablesPayload>,
) -> Option<bytes::Bytes> {
    let ctx = IntrospectionContext {
        schema: &supergraph.snapshot.schemas().consumer_schema,
        metadata: &supergraph.snapshot.schemas().metadata,
        variables,
    };
    let local = resolve_introspection(payload.doc(), payload.op(), &payload.root_type_name, &ctx);
    let crate::executor::response::value::Value::Object(local) = local else {
        return None;
    };
    let from_subgraphs = subgraph_root_keys(payload.doc(), payload.op(), &ctx);
    let mut body = b"{\"data\":{".to_vec();
    for (key, value) in local.iter().filter(|(k, _)| !from_subgraphs.contains(k)) {
        if body.len() > 9 {
            body.push(b',');
        }
        sonic_rs::to_writer(&mut body, key).ok()?;
        body.push(b':');
        sonic_rs::to_writer(&mut body, value).ok()?;
    }
    body.extend_from_slice(b"}}");
    Some(body.into())
}
