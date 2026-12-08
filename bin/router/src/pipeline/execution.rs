use std::sync::Arc;

use http::HeaderName;
use tracing::Instrument;

use crate::executor::execution::client_request_details::ClientRequestDetails;
use crate::executor::execution::plan::{
    execute_query_plan, CoerceVariablesPayload, QueryPlanExecutionResult,
};
use crate::executor::executors::common::ConnectionFingerprint;
use crate::executor::headers::response::ResponseHeaderSink;
use crate::pipeline::error::{InternalPipelineError, PipelineError};
use crate::schema_state::SelectedSupergraph;
use crate::shared_state::RouterSharedState;
use crate::executor::response::graphql_error::GraphQLError;
use crate::telemetry::metrics::graphql_metrics::GraphQLErrorMetricsRecorder;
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
    span: GraphQLOperationSpan,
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
        let output = execute_query_plan(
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
