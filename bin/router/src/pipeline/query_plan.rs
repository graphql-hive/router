use crate::pipeline::demand_control::formula::DemandControlFormulaPlan;
use std::hash::Hash;
use std::sync::Arc;

use crate::cache_state::{CacheHitMiss, EntryResultHitMissExt};
use crate::executor::execution::plan::PlanExecutionOutput;
use crate::executor::hooks::on_query_plan::{
    OnQueryPlanEndHookPayload, OnQueryPlanStartHookPayload,
};
use crate::executor::plugin_context::PluginRequestState;
use crate::executor::plugin_trait::{CacheHint, EndControlFlow, StartControlFlow};
use crate::executor::plugins::hooks;
use crate::pipeline::error::{ClientPipelineError, InternalPipelineError, PipelineError};
use crate::pipeline::normalize::GraphQLNormalizationPayload;
use crate::pipeline::progressive_override::RequestOverrideContext;
use crate::pipeline::validation::ValidationError;
use crate::query_planner::fast::ProgramError;
use crate::query_planner::utils::cancellation::CancellationToken;
use crate::schema_state::{SchemaState, SelectedSupergraph};
use crate::telemetry::traces::spans::graphql::GraphQLPlanSpan;
use crate::utils::Blake3Hasher;
use tracing::Instrument;

/// What running the operation needs: the requests to send and how to write the response, see
/// `crate::fast_exec::Program`.
#[derive(Clone)]
pub struct PlannedQuery {
    pub program: Arc<crate::fast_exec::ExecutionProgram>,
    /// The cost formula of its requests, when demand control is on
    pub demand_control: Option<Arc<DemandControlFormulaPlan>>,
}

pub enum QueryPlanResult {
    QueryPlan(PlannedQuery),
    /// A plugin answered instead
    EarlyResponse(PlanExecutionOutput),
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub async fn plan_operation_with_cache(
    supergraph: &SelectedSupergraph,
    schema_state: &SchemaState,
    normalized_operation: &GraphQLNormalizationPayload,
    operation_name: Option<&str>,
    request_override_context: &mut RequestOverrideContext,
    cancellation_token: &CancellationToken,
    plugin_req_state: &Option<PluginRequestState<'_>>,
    // written fields authorization or the plugins' filters took out: left out of the plan
    rejected_fields: &[u32],
    // the parse stage's parse of the client's text: plans keep argument values, so they're
    // made and cached by the text
    parsed: &crate::query_planner::planner::doc::Parsed,
    // what the plugins' `on_query_plan` reads, when there are plugins
    operation: Option<crate::executor::operation_view::OperationView<'_>>,
) -> Result<QueryPlanResult, PipelineError> {
    let plan_span = GraphQLPlanSpan::new();

    async {
        let mut on_end_callbacks = vec![];
        if let (Some(plugin_req_state), Some(operation)) = (plugin_req_state, operation) {
            let mut start_payload = OnQueryPlanStartHookPayload {
                router_http_request: &plugin_req_state.router_http_request,
                context: &plugin_req_state.context,
                request_context: plugin_req_state
                    .request_context
                    .for_plugin::<hooks::OnQueryPlan>(),
                operation,
                cancellation_token,
            };
            for plugin in plugin_req_state.plugins.iter() {
                let result = plugin.on_query_plan(start_payload).await;
                start_payload = result.payload;
                match result.control_flow {
                    StartControlFlow::Proceed => {}
                    StartControlFlow::EndWithResponse(response) => {
                        return Ok(QueryPlanResult::EarlyResponse(response));
                    }
                    StartControlFlow::OnEnd(callback) => on_end_callbacks.push(callback),
                }
            }
            // the hook can turn override labels on
            request_override_context.update_from(&plugin_req_state.request_context)?;
        }

        let options = &supergraph.snapshot.options.query_planner;
        let fast = &supergraph.snapshot.schemas().fast_planner;
        let query = parsed.text();
        let labels = if fast.has_labels() {
            fast.active_label_mask(request_override_context)
        } else {
            0
        };

        let metrics = &schema_state.telemetry_context.metrics;
        let plan_cache_capture = metrics.cache.plan.capture_request();
        let plan_cache_key = calculate_cache_key(
            query,
            operation_name,
            options.entity_reuse,
            labels,
            rejected_fields,
        );

        // the name is part of the request text
        let forwarded = normalized_operation
            .operation_identity
            .name
            .as_deref()
            .map(|name| (name, &*supergraph.runtime.operation_name_forward_config));

        let mut cache_hint = CacheHint::Hit;
        plan_span.record_cache_hit(true);
        let prepared = supergraph
            .runtime
            .plan_cache
            .entry(plan_cache_key)
            .or_try_insert_with(async {
                let program = fast.program(
                    query,
                    operation_name,
                    forwarded,
                    options.entity_reuse,
                    labels,
                    |sg| options.max_aliases_per_request(sg),
                    rejected_fields,
                    normalized_operation.may_defer,
                    Some(parsed),
                )?;
                // `query_planner.timeout`: a plan that took longer fails and isn't cached.
                // ponytail: checked once planning is done, the planner isn't stopped midway;
                // check the token inside its loops if plans ever take seconds
                // One without subgraph requests (introspection) had nothing to plan.
                if !program.requests.is_empty() && cancellation_token.bail_if_cancelled().is_err() {
                    return Err(ProgramError::Unplannable("query planning timed out"));
                }
                let demand_control =
                    supergraph
                        .runtime
                        .demand_control_runtime
                        .as_ref()
                        .map(|runtime| {
                            Arc::new(runtime.compile_program(
                                &program,
                                parsed.doc(),
                                operation_name,
                                &normalized_operation.root_type_name,
                                &supergraph.snapshot.schemas().supergraph_state,
                            ))
                        });
                Ok::<_, ProgramError>(PlannedQuery {
                    program,
                    demand_control,
                })
            })
            .await
            .map_err(|error| match &*error {
                ProgramError::Invalid(why) => {
                    PipelineError::from(ClientPipelineError::ValidationErrors(Arc::new(vec![
                        ValidationError {
                            locations: Vec::new(),
                            message: why.to_string(),
                            error_code: why.rule(),
                        },
                    ])))
                }
                &ProgramError::TooLarge(what) => {
                    PipelineError::from(ClientPipelineError::ValidationErrors(Arc::new(vec![
                        ValidationError {
                            locations: Vec::new(),
                            message: format!("Operation too large: {what}."),
                            error_code: "OPERATION_TOO_LARGE",
                        },
                    ])))
                }
                &ProgramError::Unplannable(why) => {
                    PipelineError::from(InternalPipelineError::QueryPlanBuildFailed(why))
                }
            })
            .into_result_with_hit_miss(|hit_miss| match hit_miss {
                CacheHitMiss::Hit => {
                    plan_span.record_cache_hit(true);
                    plan_cache_capture.finish_hit();
                }
                CacheHitMiss::Miss | CacheHitMiss::Error => {
                    cache_hint = CacheHint::Miss;
                    plan_span.record_cache_hit(false);
                    plan_cache_capture.finish_miss();
                }
            })?;

        if let Some(plugin_req_state) = plugin_req_state
            .as_ref()
            .filter(|_| !on_end_callbacks.is_empty())
        {
            let mut end_payload = OnQueryPlanEndHookPayload {
                cache_hint,
                request_context: plugin_req_state
                    .request_context
                    .for_plugin::<hooks::OnQueryPlan>(),
            };
            for callback in on_end_callbacks {
                let result = callback(end_payload);
                end_payload = result.payload;
                if let EndControlFlow::EndWithResponse(response) = result.control_flow {
                    return Ok(QueryPlanResult::EarlyResponse(response));
                }
            }
        }

        Ok(QueryPlanResult::QueryPlan(prepared))
    }
    .instrument(plan_span.clone())
    .await
}

/// The plan cache key: the client's text, the operation picked from it, and what changes the
/// plan for that text.
#[inline]
pub fn calculate_cache_key(
    query: &str,
    operation_name: Option<&str>,
    entity_reuse: bool,
    labels: u64,
    // `OperationFilterOutput::rejected_fields`: exactly what the planner masks, empty when
    // neither authorization nor a plugin filter took anything out
    rejected_fields: &[u32],
) -> u128 {
    let mut hasher = Blake3Hasher::default();
    query.hash(&mut hasher);
    operation_name.hash(&mut hasher);
    entity_reuse.hash(&mut hasher);
    labels.hash(&mut hasher);
    // an empty list hashes to nothing: the key stays what it was without plugins
    if !rejected_fields.is_empty() {
        rejected_fields.hash(&mut hasher);
    }
    hasher.finish_u128()
}
