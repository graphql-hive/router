use std::sync::Arc;

use http::HeaderName;
use tracing::Instrument;

use crate::executor::execution::client_request_details::ClientRequestDetails;
use crate::executor::execution::plan::{
    execute_query_plan, CoerceVariablesPayload, PlanExecutionOutput, QueryPlanExecutionResult,
};
use crate::executor::executors::common::ConnectionFingerprint;
use crate::executor::headers::response::ResponseHeaderSink;
use crate::executor::introspection::resolve::{resolve_introspection, IntrospectionContext};
use crate::executor::plugin_context::PluginRequestState;
use crate::executor::response::graphql_error::GraphQLError;
use crate::executor::response::value::Value;
use crate::pipeline::error::{InternalPipelineError, PipelineError};
use crate::pipeline::normalize::GraphQLNormalizationPayload;
use crate::schema_state::SelectedSupergraph;
use crate::shared_state::RouterSharedState;
use crate::telemetry::metrics::graphql_metrics::GraphQLErrorMetricsRecorder;
use crate::telemetry::traces::spans::graphql::{GraphQLExecuteSpan, GraphQLOperationSpan};

pub static EXPOSE_QUERY_PLAN_HEADER: HeaderName = HeaderName::from_static("hive-expose-query-plan");

pub struct PlannedRequest<'req> {
    pub program: Arc<crate::fast_exec::Program>,
    pub variable_payload: Arc<CoerceVariablesPayload>,
    pub client_request_details: Arc<ClientRequestDetails<'req>>,
    pub connection_fingerprint: Option<ConnectionFingerprint>,
    /// The plan the client asked to see, see `EXPOSE_QUERY_PLAN_HEADER`
    pub exposed_plan: Option<ExposedPlan>,
    pub plugin_req_state: Option<PluginRequestState<'req>>,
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
    app_state: &RouterSharedState,
    planned_request: PlannedRequest<'exec>,
    span: GraphQLOperationSpan,
    response_header_sink: ResponseHeaderSink,
) -> Result<QueryPlanExecutionResult, PipelineError> {
    let execute_span = GraphQLExecuteSpan::new();
    async {
        let not_ported = |what| PipelineError::from(InternalPipelineError::NotPortedYet(what));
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
        let output = execute_query_plan(
            &planned_request.program,
            fast,
            &variables,
            supergraph,
            app_state,
            &planned_request.client_request_details,
            planned_request.connection_fingerprint,
            &response_header_sink,
            query_plan,
            request_extensions.as_deref(),
            planned_request.plugin_req_state.as_ref(),
        )
        .await?;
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

/// The response of an operation the router answers on its own: introspection fields, resolved
/// from the consumer schema, and the root type's `__typename`, in the client's order.
pub fn answer_locally(
    payload: &GraphQLNormalizationPayload,
    supergraph: &SelectedSupergraph,
    variables: CoerceVariablesPayload,
) -> PlanExecutionOutput {
    let ctx = IntrospectionContext {
        query: payload.operation_for_introspection.clone(),
        schema: Arc::clone(&supergraph.snapshot.consumer_schema.document),
        metadata: Arc::clone(&supergraph.snapshot.metadata),
        variables: Arc::new(variables),
    };
    let resolved = match &ctx.query {
        Some(query) => resolve_introspection(query, &ctx),
        None => Value::Object(Vec::new()),
    };
    let fields = match &resolved {
        Value::Object(fields) => &fields[..],
        _ => &[],
    };
    let plan = &payload.projection_plan;
    let mut body = b"{\"data\":{".to_vec();
    let mut written: Vec<&str> = Vec::new();
    for field in plan.root_fields() {
        let key = plan.response_key(field);
        if written.contains(&key) {
            continue;
        }
        let value = if field.is_typename() {
            Value::String(payload.root_type_name.as_str().into())
        } else {
            // a field `@skip` turned off isn't there
            match fields.iter().find(|(k, _)| *k == key) {
                Some((_, value)) => value.clone(),
                None => continue,
            }
        };
        if !written.is_empty() {
            body.push(b',');
        }
        written.push(key);
        crate::fast_exec::program::json_string(&mut body, key);
        body.push(b':');
        sonic_rs::to_writer(&mut body, &value).expect("introspection values are JSON values");
    }
    body.extend_from_slice(b"}}");
    PlanExecutionOutput {
        body,
        ..Default::default()
    }
}
