use std::sync::Arc;

use http::HeaderName;
use tracing::Instrument;

use crate::executor::execution::client_request_details::ClientRequestDetails;
use crate::executor::execution::demand_control::DemandControlExecutionContext;
use crate::executor::execution::error_masking::ErrorMaskingRuntime;
use crate::executor::execution::plan::Run;
use crate::executor::execution::plan::{
    defer_query_plan, run_query_plan, subscribe_query_plan, subscription_request,
    CoerceVariablesPayload, DeferRun, Executed, PlanExecutionOutput, QueryPlanExecutionResult,
    SubscriptionRun,
};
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
use crate::telemetry::logging::targets;
use crate::telemetry::metrics::graphql_metrics::GraphQLErrorMetricsRecorder;
use crate::telemetry::traces::spans::graphql::{GraphQLExecuteSpan, GraphQLOperationSpan};
use std::collections::HashMap;
use tracing::warn;

pub static EXPOSE_QUERY_PLAN_HEADER: HeaderName = HeaderName::from_static("hive-expose-query-plan");

pub struct PlannedRequest<'req> {
    pub program: Arc<crate::fast_exec::Program>,
    pub variable_payload: Arc<CoerceVariablesPayload>,
    pub client_request_details: Arc<ClientRequestDetails<'req>>,
    pub connection_fingerprint: Option<ConnectionFingerprint>,
    /// The plan the client asked to see, see `EXPOSE_QUERY_PLAN_HEADER`
    pub exposed_plan: Option<ExposedPlan>,
    pub plugin_req_state: Option<PluginRequestState<'req>>,
    /// For the plugins' `on_execute`
    pub client_operation: ClientOperation,
    /// What plugins took out of the operation: written as null, with their errors
    pub rejected: Option<(Vec<Vec<RejectedSegment>>, Vec<GraphQLError>)>,
    /// The estimate, the limits and how to count the actual cost, when demand control is on
    pub demand_control: Option<Arc<DemandControlExecutionContext>>,
    /// The operation has `@defer`: the format the parts go out in, and when the request times
    /// out
    /// `None` for a transport that can't carry the parts
    pub defer: Option<(Option<IncrementalFormat>, Option<std::time::Instant>)>,
}

/// A segment of a rejected path, owned: a response key, or a fragment's type condition
pub enum RejectedSegment {
    Field(String),
    Fragment(String),
}

impl From<&PathSegment<'_>> for RejectedSegment {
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
        let fast = &supergraph.snapshot.fast_planner;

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
            let rejected = planned_request.rejected.take();
            let masking = supergraph.runtime.error_masking.clone();
            let errors = rejected
                .as_ref()
                .map(|(_, errors)| errors.clone())
                .unwrap_or_default()
                .into_iter()
                .map(|mut error| {
                    if let Some(masking) = masking.as_ref().as_ref() {
                        masking.apply(&mut error);
                    }
                    error
                })
                .collect();
            let sink = response_header_sink.clone();
            let finish = move |mut executed: Executed<'_, 'static>| {
                let trie = rejected
                    .as_ref()
                    .map(|(paths, _)| Trie::from_paths(&segments(paths)));
                if let Some((_, errors)) = &rejected {
                    prepend_errors(&mut executed.run, errors, masking.as_ref().as_ref());
                }
                executed.finish(trie.as_ref(), None, &sink).body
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
                errors,
                operation_span: GraphQLOperationSpan {
                    span: span.span.clone(),
                },
                demand_control: planned_request.demand_control.clone(),
                variable_payload: planned_request.variable_payload.clone(),
            };
            let output = subscribe_query_plan(sub, &planned_request.client_request_details).await?;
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
        let deferred = planned_request.defer.filter(|_| {
            program.blocks.iter().any(|b| {
                b.var.is_none_or(|v| value(v) != Some(false))
                    && b.conds.iter().any(|&c| {
                        program.conds[c as usize].iter().all(|&(v, want)| {
                            v >= crate::fast_exec::program::DEFER_ATOM
                                || value(v).unwrap_or(false) == want
                        })
                    })
            })
        });
        if let Some((format, deadline)) = deferred {
            let format = format.ok_or(ClientPipelineError::DeferTransportNotSupported)?;
            let plugins = planned_request
                .plugin_req_state
                .as_ref()
                .map(|state| DeferPlugins {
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
                rejected: rejected_paths,
                errors: rejected_errors
                    .into_iter()
                    .map(|mut error| {
                        if let Some(masking) = supergraph.runtime.error_masking.as_ref().as_ref() {
                            masking.apply(&mut error);
                        }
                        error
                    })
                    .collect(),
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
            .map(|(paths, _)| Trie::from_paths(&segments(paths)));
        let executed = run_query_plan(
            &planned_request.program,
            fast,
            &variables,
            supergraph,
            app_state,
            &planned_request.client_request_details,
            planned_request.connection_fingerprint,
            query_plan,
            request_extensions.as_deref(),
            planned_request.plugin_req_state.as_ref(),
            planned_request
                .demand_control
                .as_deref()
                .map(|dc| (dc, &planned_request.variable_payload.variables_map)),
            None,
            None,
            plugins
                .as_ref()
                .map_or(!planned_request.program.mutation, |(start, _)| {
                    start.dedupe_subgraph_requests
                }),
        )
        .await?;
        let mut executed = executed;
        let cost = planned_request.demand_control.as_deref().map(|dc| {
            let variables = &planned_request.variable_payload.variables_map;
            let actual = executed.actual_cost(dc, variables, rejected.as_ref());
            let name = planned_request.client_request_details.operation.name;
            let max = dc.operation.operation_max_cost;
            if actual > max {
                warn!(
                    target: targets::DEMAND_CONTROL,
                    operation_name = ?name,
                    actual_cost = actual,
                    estimated_cost = dc.evaluation.estimated_cost,
                    max_cost = max,
                    "actual cost exceeds max cost (not enforced)"
                );
            }
            dc.apply_expose_headers(&mut executed.response_headers, actual);
            dc.report_telemetry(actual, name, &span);
            DemandControlCost {
                estimated: dc.evaluation.estimated_cost,
                max,
                actual,
            }
        });
        let output = match (plugins, &planned_request.plugin_req_state) {
            (Some((start, callbacks)), Some(state)) => finish_with_plugins(
                executed,
                // the filters' errors, as the start hooks left them
                start.errors,
                start.extensions,
                callbacks,
                cost,
                state,
                supergraph.runtime.error_masking.as_ref().as_ref(),
                rejected.as_ref(),
                &response_header_sink,
            ),
            _ => {
                if let Some((_, errors)) = &planned_request.rejected {
                    let masking = supergraph.runtime.error_masking.as_ref().as_ref();
                    prepend_errors(&mut executed.run, errors, masking);
                }
                executed.finish(rejected.as_ref(), None, &response_header_sink)
            }
        };
        if output.error_count > 0 {
            let recorder = app_state
                .telemetry_context
                .metrics
                .graphql
                .error_recorder(Some(supergraph.snapshot.name.clone()));
            record_errors(&span, recorder.as_ref(), &output.body, output.error_count);
        }
        Ok(QueryPlanExecutionResult::Single(output))
    }
    .instrument(execute_span.span)
    .await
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
    let operation = operation.view(&supergraph.snapshot.metadata, &variables.variables_map);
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
pub(crate) struct DeferPlugins {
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
pub(crate) fn defer_end_hooks<'exec>(
    state: &'exec PluginRequestState<'exec>,
    callbacks: Vec<OnExecuteEndCallback<'exec>>,
    mut extensions: HashMap<String, sonic_rs::Value>,
    masking: Option<&ErrorMaskingRuntime>,
    run: &mut Run<'exec, 'static>,
    rejected: Option<&'exec Trie<'exec>>,
    errors: Vec<GraphQLError>,
    members: &[u8],
    has_next: bool,
    headers: &mut ResponseHeaderAggregator,
    sink: &ResponseHeaderSink,
) -> Result<DeferEnded, PlanExecutionOutput> {
    if !members.is_empty() {
        let written: HashMap<String, sonic_rs::Value> =
            sonic_rs::from_slice(members).unwrap_or_default();
        extensions.extend(written);
    }
    let mut errors = errors;
    let mut patches = None;
    if !callbacks.is_empty() {
        let size = run.arena.bodies.iter().map(|b| b.len()).sum();
        // plugins get the run itself, an empty one stands in until they give it back
        let taken = std::mem::replace(run, run.hollow());
        let mut payload = OnExecuteEndHookPayload {
            data: ResponseData::new(taken, rejected),
            errors,
            extensions,
            request_context: state.request_context.for_plugin::<hooks::OnExecute>(),
            response_size_estimate: size,
            demand_control_cost: None,
            response_headers: std::mem::take(headers),
            has_next,
        };
        let mut early = None;
        for callback in callbacks {
            let result = callback(payload);
            payload = result.payload;
            if let EndControlFlow::EndWithResponse(response) = result.control_flow {
                early = Some(response);
                break;
            }
        }
        let (taken, changes, data_errors) = payload.data.into_parts();
        *run = taken;
        if let Some(response) = early {
            sink.store(payload.response_headers);
            return Err(on_execute_output(response, sink));
        }
        *headers = payload.response_headers;
        errors = payload.errors;
        errors.extend(data_errors);
        extensions = payload.extensions;
        patches = changes;
    }
    let (errors, status) = plugin_errors(state, masking, errors);
    let members = if extensions.is_empty() {
        Vec::new()
    } else {
        sonic_rs::to_vec(&extensions).unwrap_or_default()
    };
    Ok(DeferEnded {
        errors,
        members,
        status,
        patches,
    })
}

/// What `defer_end_hooks` gives back for the primary part
pub(crate) struct DeferEnded {
    pub(crate) errors: Vec<GraphQLError>,
    /// `extensions` members, as JSON
    pub(crate) members: Vec<u8>,
    pub(crate) status: http::StatusCode,
    /// What plugins changed in the data
    pub(crate) patches: Option<Patch>,
}

/// Rejected paths as the trie takes them
pub(crate) fn segments(paths: &[Vec<RejectedSegment>]) -> Vec<Vec<PathSegment<'_>>> {
    paths
        .iter()
        .map(|path| {
            path.iter()
                .map(|segment| match segment {
                    RejectedSegment::Field(key) => PathSegment::Field(key),
                    RejectedSegment::Fragment(name) => PathSegment::Fragment(name),
                })
                .collect()
        })
        .collect()
}

/// `errors` before the run's own, masked as configured
fn prepend_errors(
    run: &mut crate::executor::execution::plan::Run<'_, '_>,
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
    if !run.s.errors.is_empty() {
        out.push(b',');
        out.extend_from_slice(&run.s.errors);
    }
    run.s.errors = out;
    run.s.error_count += errors.len();
}

/// The run's errors and extensions go to the plugins with the start hooks' ones, the end hooks
/// read and change the data in place, `on_graphql_error` sees the errors, then they're masked
/// and the response is written with the plugins' changes.
#[allow(clippy::too_many_arguments)]
fn finish_with_plugins<'exec>(
    mut executed: Executed<'exec, 'static>,
    mut errors: Vec<GraphQLError>,
    mut extensions: HashMap<String, sonic_rs::Value>,
    callbacks: Vec<OnExecuteEndCallback<'exec>>,
    cost: Option<DemandControlCost>,
    state: &'exec PluginRequestState<'exec>,
    masking: Option<&ErrorMaskingRuntime>,
    rejected: Option<&'exec Trie<'exec>>,
    response_header_sink: &ResponseHeaderSink,
) -> PlanExecutionOutput {
    let run_errors = &executed.run.s.errors;
    if !run_errors.is_empty() {
        let mut list = Vec::with_capacity(run_errors.len() + 2);
        list.push(b'[');
        list.extend_from_slice(run_errors);
        list.push(b']');
        errors.extend(sonic_rs::from_slice::<Vec<GraphQLError>>(&list).unwrap_or_default());
    }
    if !executed.extensions.is_empty() {
        let written: HashMap<String, sonic_rs::Value> =
            sonic_rs::from_slice(&executed.extensions).unwrap_or_default();
        extensions.extend(written);
    }
    let mutation = executed.run.program.mutation;
    executed.finalize_headers(!errors.is_empty());
    let mut response_headers = std::mem::take(&mut executed.response_headers);
    let mut patches = None;

    if !callbacks.is_empty() {
        let size = executed.run.arena.bodies.iter().map(|b| b.len()).sum();
        let mut payload = OnExecuteEndHookPayload {
            data: ResponseData::new(executed.run, rejected),
            errors,
            extensions,
            request_context: state.request_context.for_plugin::<hooks::OnExecute>(),
            response_size_estimate: size,
            demand_control_cost: cost,
            response_headers,
            has_next: false,
        };
        for callback in callbacks {
            let result = callback(payload);
            payload = result.payload;
            if let EndControlFlow::EndWithResponse(response) = result.control_flow {
                // an early response's own headers replace these when it has any
                response_header_sink.store(payload.response_headers);
                return on_execute_output(response, response_header_sink);
            }
        }
        let (run, changes, data_errors) = payload.data.into_parts();
        executed.run = run;
        patches = changes;
        errors = payload.errors;
        errors.extend(data_errors);
        extensions = payload.extensions;
        response_headers = payload.response_headers;
        // plugins can make the policy stricter, never cacheable for mutations or errors
        if mutation || !errors.is_empty() {
            cache_control::finalize(&mut response_headers, true, 0);
        }
    }
    executed.response_headers = response_headers;

    let (errors, status_code) = plugin_errors(state, masking, errors);
    // the errors and extensions as the writer writes them
    let s = &mut executed.run.s;
    s.errors.clear();
    for (i, error) in errors.iter().enumerate() {
        if i > 0 {
            s.errors.push(b',');
        }
        let _ = sonic_rs::to_writer(&mut s.errors, error);
    }
    s.error_count = errors.len();
    executed.extensions = if extensions.is_empty() {
        Vec::new()
    } else {
        sonic_rs::to_vec(&extensions).unwrap_or_default()
    };
    let mut output = executed.finish(rejected, patches.as_ref(), response_header_sink);
    output.status_code = status_code;
    output
}

/// Puts the response's errors on the operation's span and in the error metrics. They're read
/// back from the body, only when there are some.
fn record_errors(
    span: &GraphQLOperationSpan,
    recorder: Option<&GraphQLErrorMetricsRecorder>,
    body: &[u8],
    count: usize,
) {
    span.record_error_count(count);
    if span.is_disabled() && recorder.is_none() {
        return;
    }
    let errors: Vec<GraphQLError> = sonic_rs::get(body, &["errors"])
        .ok()
        .and_then(|errors| sonic_rs::from_str(errors.as_raw_str()).ok())
        .unwrap_or_default();
    span.record_errors(|| errors.iter().map(|e| e.into()).collect());
    if let Some(recorder) = recorder {
        recorder.record_errors(|| errors.iter().map(|e| e.extensions.code.as_deref()));
    }
}

/// The response of an operation the router answers on its own, with the plugins' `on_execute`
/// around it. Their end hooks get the data as JSON only, see `ResponseData`.
pub async fn answer_locally(
    payload: &GraphQLNormalizationPayload,
    client_operation: &ClientOperation,
    supergraph: &SelectedSupergraph,
    variables: CoerceVariablesPayload,
    state: Option<&PluginRequestState<'_>>,
    masking: Option<&ErrorMaskingRuntime>,
    response_header_sink: &ResponseHeaderSink,
) -> PlanExecutionOutput {
    let variables = Arc::new(variables);
    let Some(state) = state else {
        let mut body = b"{\"data\":".to_vec();
        body.extend_from_slice(&local_data(payload, supergraph, variables));
        body.push(b'}');
        return PlanExecutionOutput {
            body,
            ..Default::default()
        };
    };
    let start = start_payload(
        state,
        client_operation,
        &variables,
        supergraph,
        None,
        Vec::new(),
    );
    let (start, callbacks) = match run_start_hooks(state, start).await {
        Ok(started) => started,
        Err(response) => return on_execute_output(*response, response_header_sink),
    };
    let data = local_data(payload, supergraph, Arc::clone(&variables));
    let mut payload = OnExecuteEndHookPayload {
        data: ResponseData::local(data),
        errors: start.errors,
        extensions: start.extensions,
        request_context: state.request_context.for_plugin::<hooks::OnExecute>(),
        response_size_estimate: 0,
        demand_control_cost: None,
        response_headers: ResponseHeaderAggregator::default(),
        has_next: false,
    };
    for callback in callbacks {
        let result = callback(payload);
        payload = result.payload;
        if let EndControlFlow::EndWithResponse(response) = result.control_flow {
            response_header_sink.store(payload.response_headers);
            return on_execute_output(response, response_header_sink);
        }
    }
    response_header_sink.store(payload.response_headers);
    let (errors, status_code) = plugin_errors(state, masking, payload.errors);
    let error_count = errors.len();
    let mut body = b"{\"data\":".to_vec();
    body.extend_from_slice(&payload.data.into_local());
    if !errors.is_empty() {
        body.extend_from_slice(b",\"errors\":");
        let _ = sonic_rs::to_writer(&mut body, &errors);
    }
    if !payload.extensions.is_empty() {
        body.extend_from_slice(b",\"extensions\":");
        let _ = sonic_rs::to_writer(&mut body, &payload.extensions);
    }
    body.push(b'}');
    PlanExecutionOutput {
        body,
        error_count,
        status_code,
    }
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

/// A response from the subgraphs with the introspection fields next to their fields put in:
/// `__schema`, `__type` and `__typename` resolved here, every root key in the client's order.
/// The body is left as it is when its `data` isn't an object (a null that went up to it).
pub(crate) fn with_introspection(
    body: Vec<u8>,
    payload: &GraphQLNormalizationPayload,
    supergraph: &SelectedSupergraph,
    variables: Arc<CoerceVariablesPayload>,
) -> Vec<u8> {
    let ctx = IntrospectionContext {
        schema: Arc::clone(&supergraph.snapshot.consumer_schema.document),
        metadata: Arc::clone(&supergraph.snapshot.metadata),
        variables,
    };
    let local = resolve_introspection(payload.doc(), payload.op(), &payload.root_type_name, &ctx);
    let crate::executor::response::value::Value::Object(local) = local else {
        return body;
    };
    let from_subgraphs = subgraph_root_keys(payload.doc(), payload.op(), &ctx);
    splice_root_fields(&body, &local, &from_subgraphs).unwrap_or(body)
}

/// `body` with its `data` object rewritten as `local`'s keys in order: the subgraphs' value
/// for the keys in `from_subgraphs`, `local`'s for the others. A subgraph key that isn't in
/// `data` is left out: it's in a deferred part. `None` when `data` isn't an object.
fn splice_root_fields(
    body: &[u8],
    local: &[(&str, crate::executor::response::value::Value<'_>)],
    from_subgraphs: &[&str],
) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(body.len() + 256);
    out.push(b'{');
    let mut first = true;
    for entry in sonic_rs::to_object_iter(body) {
        let (key, value) = entry.ok()?;
        if !first {
            out.push(b',');
        }
        first = false;
        sonic_rs::to_writer(&mut out, &*key).ok()?;
        out.push(b':');
        if key != "data" {
            out.extend_from_slice(value.as_raw_str().as_bytes());
            continue;
        }
        if !value.as_raw_str().trim_start().starts_with('{') {
            return None;
        }
        let mut data = Vec::new();
        for field in sonic_rs::to_object_iter(value.as_raw_str()) {
            data.push(field.ok()?);
        }
        out.push(b'{');
        let mut first_field = true;
        for (key, local_value) in local {
            let raw = match from_subgraphs.contains(key) {
                true => match data
                    .iter()
                    .find(|(k, _): &&(std::borrow::Cow<'_, str>, _)| k == key)
                {
                    Some((_, raw)) => Some(raw),
                    None => continue,
                },
                false => None,
            };
            if !first_field {
                out.push(b',');
            }
            first_field = false;
            sonic_rs::to_writer(&mut out, key).ok()?;
            out.push(b':');
            match raw {
                Some(raw) => out.extend_from_slice(raw.as_raw_str().as_bytes()),
                None => sonic_rs::to_writer(&mut out, local_value).ok()?,
            }
        }
        out.push(b'}');
    }
    out.push(b'}');
    Some(out)
}

/// The data of an operation the router answers on its own: introspection fields, resolved from
/// the consumer schema, and the root type's `__typename`, in the client's order.
fn local_data(
    payload: &GraphQLNormalizationPayload,
    supergraph: &SelectedSupergraph,
    variables: Arc<CoerceVariablesPayload>,
) -> Vec<u8> {
    let ctx = IntrospectionContext {
        schema: Arc::clone(&supergraph.snapshot.consumer_schema.document),
        metadata: Arc::clone(&supergraph.snapshot.metadata),
        variables,
    };
    let resolved =
        resolve_introspection(payload.doc(), payload.op(), &payload.root_type_name, &ctx);
    let mut body = Vec::new();
    sonic_rs::to_writer(&mut body, &resolved).expect("introspection values are JSON values");
    body
}
