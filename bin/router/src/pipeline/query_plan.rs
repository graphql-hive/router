use std::hash::Hash;
use std::sync::Arc;

use crate::cache_state::{CacheHitMiss, EntryResultHitMissExt};
use crate::config::subscriptions::SubscriptionProtocol;
use crate::config::traffic_shaping::WebSocketExecuteMode;
use crate::pipeline::error::{InternalPipelineError, PipelineError};
use crate::pipeline::normalize::GraphQLNormalizationPayload;
use crate::pipeline::progressive_override::RequestOverrideContext;
use crate::query_planner::ast::hash::Blake3Hasher;
use crate::schema_state::{SchemaState, SelectedSupergraph};
use crate::telemetry::traces::spans::graphql::GraphQLPlanSpan;
use tracing::Instrument;

/// What running the operation needs: the requests to send and how to write the response, see
/// `crate::fast_exec::Program`.
#[derive(Clone)]
pub struct PlannedQuery {
    pub program: Arc<crate::fast_exec::Program>,
}

#[inline]
pub async fn plan_operation_with_cache(
    supergraph: &SelectedSupergraph,
    schema_state: &SchemaState,
    normalized_operation: &GraphQLNormalizationPayload,
    // the client's text: plans keep argument values, so they're made and cached by it
    client_query: Option<&str>,
    operation_name: Option<&str>,
    request_override_context: &RequestOverrideContext,
) -> Result<PlannedQuery, PipelineError> {
    let plan_span = GraphQLPlanSpan::new();

    async {
        let not_ported = |what| PipelineError::from(InternalPipelineError::NotPortedYet(what));
        let options = &supergraph.snapshot.options.query_planner;
        if options.max_aliases_per_request.is_some()
            || !options.subgraph_max_aliases_per_request.is_empty()
        {
            return Err(not_ported("alias limits"));
        }
        let fast = supergraph
            .snapshot
            .fast_planner
            .as_ref()
            .ok_or_else(|| not_ported("a supergraph the planner can't load"))?;
        let query = client_query.ok_or_else(|| not_ported("an operation without its text"))?;
        let labels = if fast.has_labels() {
            fast.labels_on(request_override_context)
        } else {
            0
        };

        let metrics = &schema_state.telemetry_context.metrics;
        let plan_cache_capture = metrics.cache.plan.capture_request();
        let plan_cache_key =
            calculate_cache_key(query, operation_name, options.entity_reuse, labels);

        // the name is part of the request text
        let forwarded = normalized_operation
            .operation_identity
            .name
            .as_deref()
            .map(|name| (name, &*supergraph.runtime.operation_name_forward_config));

        plan_span.record_cache_hit(true);
        let prepared = supergraph
            .runtime
            .plan_cache
            .entry(plan_cache_key)
            .or_try_insert_with(async {
                let program = fast.program(query, forwarded, options.entity_reuse, labels)?;
                Ok::<_, &'static str>(PlannedQuery { program })
            })
            .await
            .map_err(|reason| not_ported(*reason))
            .into_result_with_hit_miss(|hit_miss| match hit_miss {
                CacheHitMiss::Hit => {
                    plan_span.record_cache_hit(true);
                    plan_cache_capture.finish_hit();
                }
                CacheHitMiss::Miss | CacheHitMiss::Error => {
                    plan_span.record_cache_hit(false);
                    plan_cache_capture.finish_miss();
                }
            })?;

        // requests go out as prebuilt bodies over HTTP
        let all = &supergraph.snapshot.options;
        for r in prepared.program.requests.iter() {
            let sg = &*r.sg_name;
            let apq = all
                .traffic_shaping
                .subgraphs
                .get(sg)
                .and_then(|c| c.automatic_persisted_queries)
                .unwrap_or(all.traffic_shaping.all.automatic_persisted_queries);
            if apq {
                return Err(not_ported("subgraph APQ"));
            }
            let websocket = all.subscriptions.get_protocol_for_subgraph(sg)
                == SubscriptionProtocol::WebSocket
                && all.traffic_shaping.websocket_execute_mode(sg) != WebSocketExecuteMode::Http;
            if websocket {
                return Err(not_ported("queries over WebSocket"));
            }
        }

        Ok(prepared)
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
) -> u128 {
    let mut hasher = Blake3Hasher::default();
    query.hash(&mut hasher);
    operation_name.hash(&mut hasher);
    entity_reuse.hash(&mut hasher);
    labels.hash(&mut hasher);
    hasher.finish_u128()
}
