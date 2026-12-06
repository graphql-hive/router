//! The fast pipeline: fast-qp plans, fast-exec runs, the response is written straight from the
//! subgraph bodies. See `docs/design/new-pipeline.md`.
//!
//! A request it can't run goes through the usual pipeline, or, in strict mode, fails with the
//! reason, so a test that passes is known to have run here.

use std::sync::Arc;

use bytes::Bytes;
use fast_exec::Completion;
use futures::stream::{FuturesUnordered, StreamExt};
use http::{HeaderMap, StatusCode};

use crate::config::query_planner::FastPipelineMode;
use crate::config::subscriptions::SubscriptionProtocol;
use crate::config::traffic_shaping::WebSocketExecuteMode;
use crate::executor::execution::client_request_details::ClientRequestDetails;
use crate::executor::execution::error::{IntoPlanExecutionError, LazyPlanContext};
use crate::executor::execution::error_masking::ErrorMaskingRuntime;
use crate::executor::execution::plan::PlanExecutionOutput;
use crate::executor::executors::common::{ConnectionFingerprint, SubgraphExecutionRequest};
use crate::executor::executors::error::SubgraphExecutorError;
use crate::executor::extensions::aggregator::{apply_subgraph_extensions, ExtensionsAggregator};
use crate::executor::extensions::plan::ExtensionsPlan;
use crate::executor::headers::cache_control;
use crate::executor::headers::request::modify_subgraph_request_headers;
use crate::executor::headers::response::{
    apply_subgraph_response_headers, ResponseHeaderAggregator, ResponseHeaderSink,
};
use crate::executor::response::graphql_error::{
    GraphQLError, GraphQLErrorPath, GraphQLErrorPathSegment,
};
use crate::executor::response::subgraph_response::SubgraphResponse;
use crate::executor::response::value::Value;
use crate::pipeline::error::{InternalPipelineError, PipelineError};
use crate::pipeline::normalize::GraphQLNormalizationPayload;
use crate::query_planner::fast::FastSchema;
use crate::schema_state::SelectedSupergraph;
use crate::shared_state::RouterSharedState;

/// What the fast pipeline needs to run a request
pub struct Ready<'a> {
    pub fast: &'a FastSchema,
    pub program: Arc<fast_exec::Program>,
}

/// Whether the fast pipeline runs this request. `Ok(None)`: the usual pipeline does.
#[allow(clippy::too_many_arguments)]
pub fn gate<'a>(
    supergraph: &'a SelectedSupergraph,
    shared_state: &RouterSharedState,
    normalize_payload: &GraphQLNormalizationPayload,
    query: Option<&str>,
    operation_name: Option<&str>,
    has_plugins: bool,
    deferred: bool,
    exposes_plan: bool,
    labels: u64,
) -> Result<Option<Ready<'a>>, PipelineError> {
    let options = &supergraph.snapshot.options.query_planner;
    let mode = options.fast_pipeline;
    if mode == FastPipelineMode::Off {
        return Ok(None);
    }
    let decided = decide(
        supergraph,
        shared_state,
        normalize_payload,
        query,
        operation_name,
        has_plugins,
        deferred,
        exposes_plan,
        labels,
    );
    match decided {
        Ok(ready) => Ok(Some(ready)),
        Err(reason) if mode == FastPipelineMode::Strict => {
            Err(InternalPipelineError::FastPipelineRejected(reason).into())
        }
        Err(_) => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)]
fn decide<'a>(
    supergraph: &'a SelectedSupergraph,
    shared_state: &RouterSharedState,
    normalize_payload: &GraphQLNormalizationPayload,
    query: Option<&str>,
    operation_name: Option<&str>,
    has_plugins: bool,
    deferred: bool,
    exposes_plan: bool,
    labels: u64,
) -> Result<Ready<'a>, &'static str> {
    let options = &supergraph.snapshot.options.query_planner;
    let Some(fast) = supergraph.snapshot.fast_planner.as_ref() else {
        return Err("the fast planner can't load this supergraph");
    };
    if has_plugins {
        return Err("plugins");
    }
    if shared_state.coprocessor.is_some() {
        return Err("a coprocessor");
    }
    if supergraph.runtime.demand_control_runtime.is_some() {
        return Err("demand control");
    }
    let auth = &supergraph.runtime.authorization;
    if !auth.type_rules.is_empty() || !auth.field_rules.is_empty() {
        return Err("authorization rules");
    }
    if shared_state
        .router_config
        .jwt
        .is_jwt_extensions_forwarding_enabled()
    {
        return Err("JWT claims forwarded to subgraphs");
    }
    if normalize_payload.operation_for_introspection.is_some() {
        return Err("introspection");
    }
    if deferred {
        return Err("@defer");
    }
    if exposes_plan {
        return Err("a query plan asked for");
    }
    if options.max_aliases_per_request.is_some()
        || !options.subgraph_max_aliases_per_request.is_empty()
    {
        return Err("alias limits");
    }
    let query = query.ok_or("no query text")?;
    let forwarded = normalize_payload
        .operation_identity
        .name
        .as_deref()
        .map(|name| (name, &*supergraph.runtime.operation_name_forward_config));
    let program = fast.program(
        query,
        operation_name,
        forwarded,
        options.entity_reuse,
        labels,
    )?;
    // the fast pipeline sends prebuilt bodies over HTTP
    let all = &supergraph.snapshot.options;
    for r in program.requests.iter() {
        let sg = &*r.sg_name;
        let apq = all
            .traffic_shaping
            .subgraphs
            .get(sg)
            .and_then(|c| c.automatic_persisted_queries)
            .unwrap_or(all.traffic_shaping.all.automatic_persisted_queries);
        if apq {
            return Err("subgraph APQ");
        }
        let websocket = all.subscriptions.get_protocol_for_subgraph(sg)
            == SubscriptionProtocol::WebSocket
            && all.traffic_shaping.websocket_execute_mode(sg) != WebSocketExecuteMode::Http;
        if websocket {
            return Err("queries over WebSocket");
        }
    }
    Ok(Ready { fast, program })
}

/// Runs the request: sends each subgraph request once nothing it waits for is left, and
/// writes the client response when all are done.
pub async fn execute(
    ready: Ready<'_>,
    variables: &[u8],
    supergraph: &SelectedSupergraph,
    shared_state: &RouterSharedState,
    client_request: &ClientRequestDetails<'_>,
    connection_fingerprint: Option<ConnectionFingerprint>,
    response_header_sink: &ResponseHeaderSink,
) -> Result<PlanExecutionOutput, PipelineError> {
    let program = &*ready.program;
    let executors = &supergraph.runtime.subgraph_executor_map;
    let headers_plan = &supergraph.runtime.headers_plan;
    let masking = supergraph.runtime.error_masking.as_ref().as_ref();
    let mut run = fast_exec::Run::new(program, ready.fast.schema(), variables);
    let mut outgoing = Vec::new();
    let mut inflight = FuturesUnordered::new();
    let mut response_headers = ResponseHeaderAggregator::default();
    let extensions_plan = &*shared_state.extensions_plan;
    // bodies with `extensions`, read once everything is in
    let mut extensions: Vec<(Bytes, u32, u32)> = Vec::new();
    let mut with_bytes = 0usize;
    loop {
        run.ready(&mut outgoing);
        for fast_exec::Outgoing { request, body } in outgoing.drain(..) {
            let sg = &*program.requests[run.request_of(request) as usize].sg_name;
            let mut headers = HeaderMap::new();
            modify_subgraph_request_headers(headers_plan, sg, client_request, &mut headers)
                .with_plan_context(LazyPlanContext {
                    subgraph_name: || Some(sg.to_string()),
                    affected_path: || None,
                })?;
            let execution_request = SubgraphExecutionRequest {
                query: "",
                document_name_write_pos: 0,
                dedupe: false,
                operation_name: None,
                variables: None,
                headers,
                raw_variable_values: None,
                extensions: None,
                custom_scalar_paths: None,
                response_shape: None,
                connection_fingerprint,
                query_hash: None,
                is_query: !program.mutation,
                body: Some(body),
                unparsed_body: true,
            };
            inflight.push(async move {
                let response = executors
                    .execute(sg, execution_request, client_request, None, None)
                    .await;
                (request, sg, response)
            });
        }
        if run.is_done() {
            break;
        }
        let Some((request, sg, response)) = inflight.next().await else {
            break;
        };
        // `request` is a ticket: a request sent in parts has one per part
        let index = run.request_of(request) as usize;
        let affected = program.requests[index].affected_path.as_deref();
        let context = || LazyPlanContext {
            subgraph_name: || Some(sg.to_string()),
            affected_path: || affected.map(str::to_string),
        };
        let response = match response.with_plan_context(context()) {
            Ok(response) => response,
            Err(err) => {
                if let Some(headers) = err.subgraph_response_headers() {
                    let applied = apply_subgraph_response_headers(
                        headers_plan,
                        sg,
                        headers,
                        client_request,
                        &mut response_headers,
                    )
                    .with_plan_context(context());
                    if let Err(err) = applied {
                        run.error(&error_json(GraphQLError::from(&err), masking));
                    }
                }
                run.fail_with(request, &error_json(GraphQLError::from(&err), masking));
                continue;
            }
        };
        if let Some(headers) = &response.headers {
            let applied = apply_subgraph_response_headers(
                headers_plan,
                sg,
                headers,
                client_request,
                &mut response_headers,
            )
            .with_plan_context(context());
            if let Err(err) = applied {
                run.error(&error_json(GraphQLError::from(&err), masking));
            }
        }
        let bytes = response.bytes.unwrap_or_default();
        with_bytes += 1;
        let completion = run.complete(request, bytes.clone());
        if let Completion::Done {
            extensions: Some((a, b)),
            ..
        } = completion
        {
            if extensions_plan.propagate.is_some() {
                extensions.push((bytes.clone(), a, b));
            }
        }
        match completion {
            Completion::Done { errors: None, .. } => {}
            Completion::Done {
                errors: Some((a, b)),
                ..
            } => {
                let entity = program.requests[index].affected_path.is_some()
                    && matches!(
                        program.requests[index].kind,
                        fast_exec::program::RequestKind::Entities(_)
                    );
                subgraph_errors(
                    &mut run,
                    &bytes[a as usize..b as usize],
                    sg,
                    affected,
                    entity.then_some(request),
                    masking,
                );
            }
            Completion::Invalid => {
                // the usual reader names what's wrong with the body
                let err = SubgraphResponse::deserialize_from_bytes(bytes, None)
                    .err()
                    .unwrap_or(SubgraphExecutorError::MalformedResponse(None));
                let err = Err::<(), _>(err).with_plan_context(context()).unwrap_err();
                run.error(&error_json(GraphQLError::from(&err), masking));
                // the usual pipeline stops at the body, the status isn't reported too
                continue;
            }
        }
        if let Some(status) = response.status.filter(|s| !s.is_success()) {
            let mut error = GraphQLError::create_from_status_code(&status, sg);
            if let Some(path) = affected {
                error = error.add_affected_path(path);
            }
            run.error(&error_json(error, masking));
        }
    }
    let extensions = merged_extensions(extensions_plan, &extensions);
    let (body, error_count) = run.finish_with(&extensions);
    cache_control::finalize(
        &mut response_headers,
        program.mutation || error_count > 0,
        with_bytes,
    );
    response_header_sink.store(response_headers);
    Ok(PlanExecutionOutput {
        body,
        error_count,
        status_code: StatusCode::OK,
    })
}

/// The error as the client gets it: masked as configured
fn error_json(mut error: GraphQLError, masking: Option<&ErrorMaskingRuntime>) -> Vec<u8> {
    if let Some(masking) = masking {
        masking.apply(&mut error);
    }
    sonic_rs::to_vec(&error).unwrap_or_default()
}

/// A subgraph's `errors`, as the usual pipeline reports them: its service and the path the
/// request merged at added.
fn subgraph_errors(
    run: &mut fast_exec::Run,
    errors: &[u8],
    sg: &str,
    affected: Option<&str>,
    entity: Option<u32>,
    masking: Option<&ErrorMaskingRuntime>,
) {
    let Ok(errors) = sonic_rs::from_slice::<Vec<GraphQLError>>(errors) else {
        return;
    };
    for mut error in errors {
        // `_entities.<i>.…` points at the entity target it's for
        if let Some(request) = entity {
            error.path = error.path.take().and_then(|p| target_path(run, request, p));
        }
        error = error.add_subgraph_name(sg);
        if let Some(path) = affected {
            error = error.add_affected_path(path);
        }
        run.error(&error_json(error, masking));
    }
}

/// The subgraphs' `extensions`, merged as configured, as a JSON object (empty for none)
fn merged_extensions(plan: &ExtensionsPlan, bodies: &[(Bytes, u32, u32)]) -> Vec<u8> {
    if bodies.is_empty() {
        return Vec::new();
    }
    let values: Vec<Value> = bodies
        .iter()
        .filter_map(|(body, a, b)| sonic_rs::from_slice(&body[*a as usize..*b as usize]).ok())
        .collect();
    let mut aggregator = ExtensionsAggregator::default();
    for value in &values {
        apply_subgraph_extensions(plan, value, &mut aggregator);
    }
    let mut merged = std::collections::HashMap::new();
    aggregator.merge_into(&mut merged);
    if merged.is_empty() {
        return Vec::new();
    }
    sonic_rs::to_vec(&merged).unwrap_or_default()
}

/// An entity error's path, `["_entities", i, …]`, as the place in the response entity `i` went
fn target_path(
    run: &fast_exec::Run,
    request: u32,
    path: GraphQLErrorPath,
) -> Option<GraphQLErrorPath> {
    let [GraphQLErrorPathSegment::String(alias), GraphQLErrorPathSegment::Index(i), rest @ ..] =
        path.segments.as_slice()
    else {
        return None;
    };
    let target = run.entity_target_path(request, alias, *i as u32)?;
    let mut segments: Vec<GraphQLErrorPathSegment> = target
        .into_iter()
        .map(|s| match s {
            fast_exec::PathSeg::Key(k) => GraphQLErrorPathSegment::String(k.to_string()),
            fast_exec::PathSeg::Index(i) => GraphQLErrorPathSegment::Index(i),
        })
        .collect();
    segments.extend_from_slice(rest);
    Some(GraphQLErrorPath { segments })
}
