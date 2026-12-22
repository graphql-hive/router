use crate::pipeline::demand_control::formula::DemandControlFormulaPlan;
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
use crate::query_planner::utils::cancellation::CancellationToken;
use crate::query_planner::{PlanningInput, ProgramError};
use crate::schema_state::{SchemaState, SelectedSupergraph};
use crate::telemetry::traces::spans::graphql::GraphQLPlanSpan;
use tracing::Instrument;

/// What running the operation needs: the requests to send and how to write the response, see
/// `crate::executor::program::ExecutionProgram`.
#[derive(Clone)]
pub struct PlannedQuery {
    pub program: Arc<crate::executor::program::ExecutionProgram>,
    /// The cost formula of its requests, when demand control is on
    pub demand_control: Option<Arc<DemandControlFormulaPlan>>,
}

/// Whether planning `program` went past `query_planner.timeout`. An operation without subgraph
/// requests (introspection) had nothing to plan, so it isn't timed.
pub(crate) fn planning_timed_out(
    program: &crate::executor::program::ExecutionProgram,
    timeout: &CancellationToken,
) -> bool {
    !program.requests.is_empty() && timeout.bail_if_cancelled().is_err()
}

pub enum QueryPlanResult {
    QueryPlan {
        planned: PlannedQuery,
        /// The override labels the plan was made with, as `PlanningInput::labels`
        labels: u64,
    },
    /// A plugin answered instead
    EarlyResponse(PlanExecutionOutput),
}

#[inline]
#[allow(clippy::too_many_arguments)]
pub async fn plan_operation_with_cache<'p>(
    supergraph: &SelectedSupergraph,
    schema_state: &SchemaState,
    normalized_operation: &GraphQLNormalizationPayload,
    // What the plan is made from, given the override labels. Those are known here, after the
    // plugins' `on_query_plan` hooks, which can turn more of them on.
    planning: &(dyn Fn(u64) -> PlanningInput<'p> + Sync),
    request_override_context: &mut RequestOverrideContext,
    cancellation_token: &CancellationToken,
    plugin_req_state: &Option<PluginRequestState<'_>>,
    // The operation the plugins' `on_query_plan` hooks read. It's `None` without plugins.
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
        let planner = &supergraph.snapshot.schemas().planner;
        let labels = if planner.has_labels() {
            planner.active_label_mask(request_override_context)
        } else {
            0
        };
        let input = &planning(labels);

        let metrics = &schema_state.telemetry_context.metrics;
        let plan_cache_capture = metrics.cache.plan.capture_request();
        let plan_cache_key = input.cache_key();

        // The operation's name is part of the request text, for the subgraphs it's forwarded to.
        let forwarded_operation_name = normalized_operation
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
                let program = planner.program(
                    input,
                    forwarded_operation_name,
                    |sg| options.max_aliases_per_request(sg),
                    cancellation_token.deadline(),
                )?;
                // The planner gives up at the `query_planner.timeout` deadline, and a plan
                // that was done after it (printing and building the program) fails too.
                // Neither is cached.
                if planning_timed_out(&program, cancellation_token) {
                    return Err(ProgramError::Unplannable("query planning timed out".into()));
                }
                let demand_control =
                    supergraph
                        .runtime
                        .demand_control_runtime
                        .as_ref()
                        .map(|runtime| {
                            Arc::new(runtime.compile_program(
                                &program,
                                input.parsed.doc(),
                                input.name,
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
                ProgramError::Unplannable(why) => {
                    PipelineError::from(InternalPipelineError::QueryPlanBuildFailed(why.clone()))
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

        Ok(QueryPlanResult::QueryPlan {
            planned: prepared,
            labels,
        })
    }
    .instrument(plan_span.clone())
    .await
}
