use std::sync::Arc;

use crate::fast_exec::Completion;
use bytes::Bytes;
use futures::stream::{FuturesUnordered, StreamExt};
use http::{HeaderMap, HeaderName, StatusCode};
use tracing::Instrument;

use crate::executor::execution::client_request_details::ClientRequestDetails;
use crate::executor::execution::error::{IntoPlanExecutionError, LazyPlanContext};
use crate::executor::execution::error_masking::ErrorMaskingRuntime;
use crate::executor::execution::plan::{
    CoerceVariablesPayload, PlanExecutionOutput, QueryPlanExecutionResult,
};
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
use crate::query_planner::fast::FastSchema;
use crate::schema_state::SelectedSupergraph;
use crate::shared_state::RouterSharedState;
use crate::telemetry::traces::spans::graphql::{GraphQLExecuteSpan, GraphQLOperationSpan};

pub static EXPOSE_QUERY_PLAN_HEADER: HeaderName = HeaderName::from_static("hive-expose-query-plan");

pub struct PlannedRequest<'req> {
    pub program: Arc<crate::fast_exec::Program>,
    pub variable_payload: Arc<CoerceVariablesPayload>,
    pub client_request_details: Arc<ClientRequestDetails<'req>>,
    pub connection_fingerprint: Option<ConnectionFingerprint>,
}

#[inline]
pub async fn execute_plan<'exec>(
    supergraph: &SelectedSupergraph,
    app_state: &RouterSharedState,
    planned_request: PlannedRequest<'exec>,
    _span: GraphQLOperationSpan,
    response_header_sink: ResponseHeaderSink,
) -> Result<QueryPlanExecutionResult, PipelineError> {
    let execute_span = GraphQLExecuteSpan::new();
    async {
        let not_ported = |what| PipelineError::from(InternalPipelineError::NotPortedYet(what));
        if app_state.router_config.query_planner.allow_expose
            && planned_request
                .client_request_details
                .headers
                .contains_key(&EXPOSE_QUERY_PLAN_HEADER)
        {
            return Err(not_ported("a query plan asked for"));
        }
        if app_state
            .router_config
            .jwt
            .is_jwt_extensions_forwarding_enabled()
        {
            return Err(not_ported("JWT claims forwarded to subgraphs"));
        }
        let fast = supergraph
            .snapshot
            .fast_planner
            .as_ref()
            .ok_or_else(|| not_ported("a supergraph the planner can't load"))?;

        // the coerced values, defaults included
        let variables = match &planned_request.variable_payload.variables_map {
            Some(map) => sonic_rs::to_vec(map).unwrap_or_default(),
            None => Vec::new(),
        };
        let output = run_program(
            &planned_request.program,
            fast,
            &variables,
            supergraph,
            app_state,
            &planned_request.client_request_details,
            planned_request.connection_fingerprint,
            &response_header_sink,
        )
        .await?;
        Ok(QueryPlanExecutionResult::Single(output))
    }
    .instrument(execute_span.span)
    .await
}

/// Runs the request: sends each subgraph request once nothing it waits for is left, and
/// writes the client response when all are done.
#[allow(clippy::too_many_arguments)]
async fn run_program(
    program: &crate::fast_exec::Program,
    fast: &FastSchema,
    variables: &[u8],
    supergraph: &SelectedSupergraph,
    shared_state: &RouterSharedState,
    client_request: &ClientRequestDetails<'_>,
    connection_fingerprint: Option<ConnectionFingerprint>,
    response_header_sink: &ResponseHeaderSink,
) -> Result<PlanExecutionOutput, PipelineError> {
    let executors = &supergraph.runtime.subgraph_executor_map;
    let headers_plan = &supergraph.runtime.headers_plan;
    let masking = supergraph.runtime.error_masking.as_ref().as_ref();
    let mut run = crate::fast_exec::Run::new(program, fast.schema(), variables);
    let mut outgoing = Vec::new();
    let mut inflight = FuturesUnordered::new();
    let mut response_headers = ResponseHeaderAggregator::default();
    let extensions_plan = &*shared_state.extensions_plan;
    // bodies with `extensions`, read once everything is in
    let mut extensions: Vec<(Bytes, u32, u32)> = Vec::new();
    let mut with_bytes = 0usize;
    loop {
        run.ready(&mut outgoing);
        for crate::fast_exec::Outgoing { request, body } in outgoing.drain(..) {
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
                        crate::fast_exec::program::RequestKind::Entities(_)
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
    run: &mut crate::fast_exec::Run,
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
    run: &crate::fast_exec::Run,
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
            crate::fast_exec::PathSeg::Key(k) => GraphQLErrorPathSegment::String(k.to_string()),
            crate::fast_exec::PathSeg::Index(i) => GraphQLErrorPathSegment::Index(i),
        })
        .collect();
    segments.extend_from_slice(rest);
    Some(GraphQLErrorPath { segments })
}
