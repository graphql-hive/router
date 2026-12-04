//! The fast pipeline: fast-qp plans, fast-exec runs, the response is written straight from the
//! subgraph bodies. See `docs/design/new-pipeline.md`.
//!
//! A request it can't run goes through the usual pipeline, or, in strict mode, fails with the
//! reason, so a test that passes is known to have run here.

use std::sync::Arc;

use fast_exec::Completion;
use futures::stream::{FuturesUnordered, StreamExt};
use http::{HeaderMap, StatusCode};

use crate::config::query_planner::FastPipelineMode;
use crate::executor::execution::client_request_details::ClientRequestDetails;
use crate::executor::execution::error::{IntoPlanExecutionError, LazyPlanContext};
use crate::executor::execution::plan::PlanExecutionOutput;
use crate::executor::executors::common::{ConnectionFingerprint, SubgraphExecutionRequest};
use crate::executor::executors::error::SubgraphExecutorError;
use crate::executor::headers::request::modify_subgraph_request_headers;
use crate::executor::response::graphql_error::GraphQLError;
use crate::executor::response::subgraph_response::SubgraphResponse;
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
    // ponytail: not yet, the planner has to emit entity reuse sources first
    if options.entity_reuse {
        return Err("entity reuse");
    }
    if options.max_aliases_per_request.is_some()
        || !options.subgraph_max_aliases_per_request.is_empty()
    {
        return Err("alias limits");
    }
    let query = query.ok_or("no query text")?;
    let program = fast.program(query, operation_name)?;
    Ok(Ready { fast, program })
}

/// Runs the request: sends each subgraph request once nothing it waits for is left, and
/// writes the client response when all are done.
pub async fn execute(
    ready: Ready<'_>,
    variables: &[u8],
    supergraph: &SelectedSupergraph,
    client_request: &ClientRequestDetails<'_>,
    connection_fingerprint: Option<ConnectionFingerprint>,
) -> Result<PlanExecutionOutput, PipelineError> {
    let program = &*ready.program;
    let executors = &supergraph.runtime.subgraph_executor_map;
    let headers_plan = &supergraph.runtime.headers_plan;
    let mut run = fast_exec::Run::new(program, ready.fast.schema(), variables);
    let mut outgoing = Vec::new();
    let mut inflight = FuturesUnordered::new();
    loop {
        run.ready(&mut outgoing);
        for fast_exec::Outgoing { request, body } in outgoing.drain(..) {
            let sg = &*program.requests[request as usize].sg_name;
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
        let affected = program.requests[request as usize].affected_path.as_deref();
        let context = || LazyPlanContext {
            subgraph_name: || Some(sg.to_string()),
            affected_path: || affected.map(str::to_string),
        };
        let response = match response.with_plan_context(context()) {
            Ok(response) => response,
            Err(err) => {
                run.fail_with(request, &error_json(&GraphQLError::from(&err)));
                continue;
            }
        };
        let bytes = response.bytes.unwrap_or_default();
        match run.complete(request, bytes.clone()) {
            Completion::Done { errors: None } => {}
            Completion::Done {
                errors: Some((a, b)),
            } => {
                let entity = program.requests[request as usize].affected_path.is_some()
                    && matches!(
                        program.requests[request as usize].kind,
                        fast_exec::program::RequestKind::Entities(_)
                    );
                subgraph_errors(
                    &mut run,
                    &bytes[a as usize..b as usize],
                    sg,
                    affected,
                    entity,
                );
            }
            Completion::Invalid => {
                // the usual reader names what's wrong with the body
                let err = SubgraphResponse::deserialize_from_bytes(bytes, None)
                    .err()
                    .unwrap_or(SubgraphExecutorError::MalformedResponse(None));
                let err = Err::<(), _>(err).with_plan_context(context()).unwrap_err();
                run.error(&error_json(&GraphQLError::from(&err)));
                // the usual pipeline stops at the body, the status isn't reported too
                continue;
            }
        }
        if let Some(status) = response.status.filter(|s| !s.is_success()) {
            let mut error = GraphQLError::create_from_status_code(&status, sg);
            if let Some(path) = affected {
                error = error.add_affected_path(path);
            }
            run.error(&error_json(&error));
        }
    }
    let (body, error_count) = run.finish();
    Ok(PlanExecutionOutput {
        body,
        error_count,
        status_code: StatusCode::OK,
    })
}

fn error_json(error: &GraphQLError) -> Vec<u8> {
    sonic_rs::to_vec(error).unwrap_or_default()
}

/// A subgraph's `errors`, as the usual pipeline reports them: its service and the path the
/// request merged at added.
fn subgraph_errors(
    run: &mut fast_exec::Run,
    errors: &[u8],
    sg: &str,
    affected: Option<&str>,
    entity: bool,
) {
    let Ok(errors) = sonic_rs::from_slice::<Vec<GraphQLError>>(errors) else {
        return;
    };
    for mut error in errors {
        // ponytail: entity error paths are dropped, remap them to the entity targets' paths
        if entity {
            error.path = None;
        }
        error = error.add_subgraph_name(sg);
        if let Some(path) = affected {
            error = error.add_affected_path(path);
        }
        run.error(&error_json(&error));
    }
}
