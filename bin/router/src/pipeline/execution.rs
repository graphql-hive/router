use crate::executor::execution::client_request_details::ClientRequestDetails;
use crate::executor::execution::demand_control::DemandControlExecutionContext;
use crate::executor::execution::jwt_forward::JwtAuthForwardingPlan;
use crate::executor::execution::operation_name::OperationNameFactory;
use crate::executor::execution::plan::{
    execute_query_plan_with_context, CoerceVariablesPayload, DeferExecution,
    ExecutionResultExtensions, PlanExecutionOutput, QueryPlanExecutionOpts,
    QueryPlanExecutionResult, SingleResponseKind,
};
use crate::executor::executors::common::ConnectionFingerprint;
use crate::executor::headers::response::ResponseHeaderSink;
use crate::pipeline::error::{ClientPipelineError, InternalPipelineError, PipelineError};
use crate::pipeline::normalize::GraphQLNormalizationPayload;
use crate::schema_state::SelectedSupergraph;
use crate::shared_state::RouterSharedState;
use crate::telemetry::traces::spans::graphql::{GraphQLExecuteSpan, GraphQLOperationSpan};

use crate::executor::introspection::resolve::IntrospectionContext;
use crate::executor::plugin_context::PluginRequestState;
use crate::executor::request_context::SharedRequestContext;
use crate::executor::response::graphql_error::GraphQLError;
use crate::query_planner::planner::plan_nodes::QueryPlan;
use http::HeaderName;
use sonic_rs::json;
use std::sync::Arc;
use tracing::Instrument;

pub static EXPOSE_QUERY_PLAN_HEADER: HeaderName = HeaderName::from_static("hive-expose-query-plan");

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExposeQueryPlanMode {
    Yes,
    No,
    DryRun,
}

pub struct PlannedRequest<'req> {
    pub normalized_payload: Arc<GraphQLNormalizationPayload>,
    pub query_plan_payload: &'req QueryPlan,
    pub variable_payload: Arc<CoerceVariablesPayload>,
    pub client_request_details: Arc<ClientRequestDetails<'req>>,
    pub initial_errors: Vec<GraphQLError>,
    pub demand_control_execution_context: Option<DemandControlExecutionContext>,
    pub plugin_req_state: Option<PluginRequestState<'req>>,
    pub connection_fingerprint: Option<ConnectionFingerprint>,
    /// Set when the operation has an active `@defer`.
    pub defer: Option<DeferExecution>,
}

#[inline]
pub async fn execute_plan<'exec>(
    supergraph: &SelectedSupergraph,
    app_state: &RouterSharedState,
    planned_request: PlannedRequest<'exec>,
    span: GraphQLOperationSpan,
    response_header_sink: ResponseHeaderSink,
) -> Result<QueryPlanExecutionResult, PipelineError> {
    let context = planned_request
        .plugin_req_state
        .as_ref()
        .map(|state| state.request_context.clone())
        .unwrap_or_default();
    execute_plan_with_context(
        supergraph,
        app_state,
        planned_request,
        span,
        response_header_sink,
        context,
    )
    .await
}

pub(super) async fn execute_plan_with_context<'exec>(
    supergraph: &SelectedSupergraph,
    app_state: &RouterSharedState,
    planned_request: PlannedRequest<'exec>,
    span: GraphQLOperationSpan,
    response_header_sink: ResponseHeaderSink,
    request_context: SharedRequestContext,
) -> Result<QueryPlanExecutionResult, PipelineError> {
    let execute_span = GraphQLExecuteSpan::new();

    let introspection_context = IntrospectionContext {
        query: planned_request
            .normalized_payload
            .operation_for_introspection
            .clone(),
        schema: Arc::clone(&supergraph.snapshot.planner.consumer_schema.document),
        metadata: Arc::clone(&supergraph.snapshot.metadata),
        variables: planned_request.variable_payload.clone(),
    };
    async {
        let mut extensions = ExecutionResultExtensions::default();

        let mut expose_query_plan = ExposeQueryPlanMode::No;
        if app_state.router_config.query_planner.allow_expose {
            if let Some(expose_qp_header) = planned_request
                .client_request_details
                .headers
                .get(&EXPOSE_QUERY_PLAN_HEADER)
            {
                let str_value = expose_qp_header.to_str().unwrap_or_default().trim();
                match str_value {
                    "true" => expose_query_plan = ExposeQueryPlanMode::Yes,
                    "dry-run" => expose_query_plan = ExposeQueryPlanMode::DryRun,
                    _ => {}
                }
            }
        }

        if matches!(
            expose_query_plan,
            ExposeQueryPlanMode::Yes | ExposeQueryPlanMode::DryRun
        ) {
            extensions.query_plan = Some(planned_request.query_plan_payload);
        }

        if matches!(expose_query_plan, ExposeQueryPlanMode::DryRun) {
            // a deferred run shows its plan with `Defer` nodes, see `execute_deferred`
            let display_plan = planned_request
                .defer
                .as_ref()
                .map(DeferExecution::display_plan);
            let extensions = ExecutionResultExtensions {
                query_plan: Some(
                    display_plan
                        .as_ref()
                        .unwrap_or(planned_request.query_plan_payload),
                ),
                extensions: extensions.extensions,
            };
            let body = sonic_rs::to_vec(&json!({
                "extensions": extensions,
            }))
            .map_err(InternalPipelineError::QueryPlanSerializationFailed)?;

            return Ok(QueryPlanExecutionResult::Single(
                PlanExecutionOutput {
                    body,
                    ..Default::default()
                },
                SingleResponseKind::Result,
            ));
        }

        // taken before the run starts, so a waiting operation holds none of its state. A plan
        // that calls no subgraph (`__typename`, introspection) is cheap and would only teach
        // the limiter a baseline no subgraph call can match.
        let calls_subgraphs =
            planned_request.query_plan_payload.node().is_some() || planned_request.defer.is_some();
        let permit = match &app_state.execution_limiter {
            Some(limiter) if calls_subgraphs => {
                Some(limiter.acquire().await.map_err(|rejected| {
                    PipelineError::from(ClientPipelineError::Overloaded {
                        status: rejected.status,
                        response_headers: vec![(
                            http::header::RETRY_AFTER,
                            http::HeaderValue::from(rejected.retry_after),
                        )],
                    })
                })?)
            }
            _ => None,
        };

        let jwt_auth_forwarding: Option<JwtAuthForwardingPlan> = if app_state
            .router_config
            .jwt
            .is_jwt_extensions_forwarding_enabled()
        {
            planned_request
                .client_request_details
                .jwt
                .build_forwarding_plan(
                    &app_state
                        .router_config
                        .jwt
                        .forward_claims_to_upstream_extensions
                        .field_name,
                    app_state
                        .router_config
                        .jwt
                        .forward_claims_to_upstream_extensions
                        .include_claims
                        .as_deref(),
                )?
        } else {
            None
        };

        let operation_name = planned_request.client_request_details.operation.name;
        let opts = QueryPlanExecutionOpts {
            query_plan: planned_request.query_plan_payload,
            operation_for_plan: planned_request
                .normalized_payload
                .operation_for_plan
                .clone(),
            projection_plan: planned_request.normalized_payload.projection_plan.clone(),
            headers_plan: supergraph.runtime.headers_plan.clone(),
            extensions_plan: app_state.extensions_plan.clone(),
            variable_values: planned_request.variable_payload.clone(),
            extensions,
            client_request: planned_request.client_request_details,
            introspection_context: introspection_context.into(),
            operation_type_name: planned_request.normalized_payload.root_type_name.clone(),
            operation_kind: planned_request.normalized_payload.operation_kind.clone(),
            jwt_auth_forwarding: jwt_auth_forwarding.map(|j| j.into()),
            graphql_error_recorder: app_state
                .telemetry_context
                .metrics
                .graphql
                .error_recorder(Some(supergraph.snapshot.name.clone())),
            demand_control_context: planned_request
                .demand_control_execution_context
                .map(|d| d.into()),
            executors: Arc::clone(&supergraph.runtime.subgraph_executor_map),
            initial_errors: planned_request.initial_errors,
            span,
            plugin_req_state: planned_request.plugin_req_state,
            operation_name_factory: OperationNameFactory::new(
                supergraph.runtime.operation_name_forward_config.clone(),
                operation_name,
            ),
            response_header_sink,
            error_masking_runtime: supergraph.runtime.error_masking.clone(),
            connection_fingerprint: planned_request.connection_fingerprint,
            defer: planned_request.defer,
        };
        // boxed, so the handler future doesn't carry the run's state while it waits for a permit
        let result = Box::pin(execute_query_plan_with_context(request_context, opts)).await;
        // the run finished, so it's timed; a run cut short drops the permit untimed
        if let Some(permit) = permit {
            permit.finish();
        }

        Ok(result?)
    }
    .instrument(execute_span.span)
    .await
}
