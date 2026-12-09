use std::hash::{Hash, Hasher};
use std::sync::Arc;

use crate::cache_state::{CacheHitMiss, EntryValueHitMissExt};
use crate::executor::hooks::on_graphql_validation::{
    OnGraphQLValidationEndHookPayload, OnGraphQLValidationStartHookPayload,
};
use crate::executor::operation_view::OperationView;
use crate::executor::plugin_context::PluginRequestState;
use crate::executor::plugin_trait::{CacheHint, EndControlFlow, StartControlFlow};
use crate::executor::plugins::hooks;
use crate::executor::schema_view::SchemaView;
use crate::pipeline::error::{ClientPipelineError, PipelineError};
use crate::pipeline::parser::GraphQLParserPayload;
use crate::pipeline::validation::fast::to_graphql_tools;
use crate::schema_state::SelectedSupergraph;
use crate::shared_state::RouterSharedState;
use crate::telemetry::logging::targets;
use crate::telemetry::traces::spans::graphql::GraphQLValidateSpan;
use crate::SchemaState;
use graphql_tools::parser::Pos;
use graphql_tools::validation::utils::ValidationError;
use graphql_tools::validation::validate::validate;
use tracing::{debug, warn, Instrument};
use xxhash_rust::xxh3::Xxh3;
pub mod defer_in_subscription_rule;
pub mod fast;
pub mod max_aliases_rule;
pub mod max_defers_rule;
pub mod max_depth_rule;
pub mod max_directives_rule;
mod shared;

#[inline]
pub async fn validate_operation_with_cache(
    supergraph: &SelectedSupergraph,
    schema_state: &SchemaState,
    app_state: &RouterSharedState,
    parser_payload: &GraphQLParserPayload,
    query: &str,
    variables: &std::collections::HashMap<String, sonic_rs::Value>,
    plugin_req_state: &Option<PluginRequestState<'_>>,
) -> Result<Option<ntex::http::Response>, PipelineError> {
    let validate_span = GraphQLValidateSpan::new();

    async {
        let mut errors = None;
        let mut on_end_callbacks = vec![];
        let mut validation_schema = supergraph.snapshot.consumer_schema.clone();
        // graphql-tools' document, there when plugins are registered
        let mut validation_operation = parser_payload.document.clone();
        let mut validation_plan = app_state.validation_plan.clone();
        let mut rules = Vec::new();
        // plugins that leave graphql-tools' inputs alone get the fast validation
        let mut untouched = true;

        if let Some(plugin_req_state) = plugin_req_state {
            let mut start_payload = OnGraphQLValidationStartHookPayload {
                router_http_request: &plugin_req_state.router_http_request,
                context: &plugin_req_state.context,
                request_context: plugin_req_state
                    .request_context
                    .for_plugin::<hooks::OnGraphqlValidation>(),
                schema: validation_schema,
                document: validation_operation
                    .clone()
                    .unwrap_or_else(|| Arc::new(to_graphql_tools(parser_payload.parsed.doc()))),
                validation_plan,
                errors,
                metadata: &supergraph.snapshot.metadata,
                operation_name: parser_payload.operation_name.as_deref(),
                variables,
                rules: Vec::new(),
            };

            for plugin in plugin_req_state.plugins.iter() {
                let result = plugin.on_graphql_validation(start_payload).await;
                start_payload = result.payload;
                match result.control_flow {
                    StartControlFlow::Proceed => {
                        // continue to next plugin
                    }
                    StartControlFlow::EndWithResponse(response) => {
                        debug!(target: targets::GRAPHQL_VALIDATION, "plugin returned early response during validation phase");

                        return Ok(Some(response));
                    }
                    StartControlFlow::OnEnd(callback) => {
                        // store the callback to be called later
                        on_end_callbacks.push(callback);
                    }
                }
            }

            untouched = Arc::ptr_eq(&supergraph.snapshot.consumer_schema, &start_payload.schema)
                && validation_operation
                    .as_ref()
                    .is_some_and(|document| Arc::ptr_eq(document, &start_payload.document))
                && Arc::ptr_eq(&app_state.validation_plan, &start_payload.validation_plan);
            validation_schema = start_payload.schema;
            validation_operation = Some(start_payload.document);
            validation_plan = start_payload.validation_plan;
            errors = start_payload.errors;
            rules = start_payload.rules;
        }

        let cache_key = {
            let mut hasher = Xxh3::new();
            validation_schema.hash.hash(&mut hasher);
            validation_plan.hash.hash(&mut hasher);
            parser_payload.cache_key.hash(&mut hasher);
            hasher.finish()
        };

        let mut cache_hint = CacheHint::Hit;

        let mut errors = match errors {
            Some(errors) => errors,
            None => {
                let metrics = &schema_state.telemetry_context.metrics;
                let validate_cache_capture = metrics.cache.validate.capture_request();
                supergraph
                    .runtime
                    .validate_cache
                    .entry(cache_key)
                    .or_insert_with(async {
                        // same errors either way, so both share the cache
                        let fast = untouched
                            .then(|| {
                                fast_validation(
                                    supergraph,
                                    app_state,
                                    query,
                                    Some(&parser_payload.parsed),
                                )
                            })
                            .flatten();
                        let res = fast.unwrap_or_else(|| {
                            let document = validation_operation.clone().unwrap_or_else(|| {
                                Arc::new(to_graphql_tools(parser_payload.parsed.doc()))
                            });
                            validate(&validation_schema.document, &document, &validation_plan)
                        });
                        Arc::new(res)
                    })
                    .await
                    .into_value_with_hit_miss(|r| match r {
                        CacheHitMiss::Hit => {
                            validate_span.record_cache_hit(true);
                            validate_cache_capture.finish_hit();
                        }
                        CacheHitMiss::Miss | CacheHitMiss::Error => {
                            cache_hint = CacheHint::Miss;
                            validate_span.record_cache_hit(false);
                            validate_cache_capture.finish_miss();
                        }
                    })
            }
        };

        // the plugins' rules, after the router's own; not cached, they may read the request
        let view = validation_operation
            .as_deref()
            .filter(|_| !rules.is_empty() && errors.is_empty())
            .and_then(|document| {
                OperationView::from_document(
                    document,
                    parser_payload.operation_name.as_deref(),
                    &supergraph.snapshot.metadata,
                    variables,
                )
            });
        if let Some(operation) = view {
            let schema = SchemaView::new(&validation_schema.document);
            let mut found = Vec::new();
            for rule in &rules {
                rule(&operation, &schema, &mut found);
            }
            if !found.is_empty() {
                errors = Arc::new(found);
            }
        }

        if !on_end_callbacks.is_empty() {
            let mut end_payload = OnGraphQLValidationEndHookPayload {
                errors,
                cache_hint,
                request_context: plugin_req_state
                    .as_ref()
                    .map(|state| {
                        state
                            .request_context
                            .for_plugin::<hooks::OnGraphqlValidation>()
                    })
                    .expect("plugin state to exist as end callbacks are not empty"),
            };
            for callback in on_end_callbacks {
                let result = callback(end_payload);
                end_payload = result.payload;
                match result.control_flow {
                    EndControlFlow::Proceed => {
                        // continue to next callback
                    }
                    EndControlFlow::EndWithResponse(response) => {
                        debug!(target: targets::GRAPHQL_VALIDATION, "plugin returned early response during validation phase (on-end)");

                        return Ok(Some(response));
                    }
                }
            }
            errors = end_payload.errors;
        }

        if !errors.is_empty() {
            warn!(target: targets::GRAPHQL_VALIDATION, total_errors = errors.len(), "GraphQL validation failed");
            debug!(target: targets::GRAPHQL_VALIDATION, errors = ?errors, document = parser_payload.parsed.text(), "validation errors");

            return Err(ClientPipelineError::ValidationErrors(errors).into());
        }

        Ok(None)
    }
    .instrument(validate_span.clone())
    .await
}

/// `fast`'s errors, the same ones graphql-tools gives. `None` when it can't run here: no
/// fast schema (plugins are registered), an option it doesn't do, or a document only
/// graphql-tools' parser takes.
fn fast_validation(
    supergraph: &SelectedSupergraph,
    app_state: &RouterSharedState,
    query: &str,
    // the parse stage's, when it parsed this text
    parsed: Option<&crate::query_planner::planner::doc::Parsed>,
) -> Option<Vec<ValidationError>> {
    let schema = supergraph.snapshot.fast_validation.as_ref()?;
    let config = app_state.router_config;
    if config.validation.disable_unknown_input_fields_validation {
        return None;
    }
    let held;
    let doc = match parsed.filter(|p| p.text() == query) {
        Some(parsed) => parsed.doc(),
        None => {
            held = crate::pipeline::validation::fast::parse(query).ok()?;
            &held
        }
    };
    let limits = &config.limits;
    let options = crate::pipeline::validation::fast::Options {
        disable_int_value_range_validation: config.validation.disable_int_value_range_validation,
        max_depth: limits
            .max_depth
            .as_ref()
            .map(|c| crate::pipeline::validation::fast::MaxDepth {
                n: c.n,
                ignore_introspection: c.ignore_introspection,
                flatten_fragments: c.flatten_fragments,
            }),
        max_directives: limits.max_directives.as_ref().map(|c| c.n),
        defer: config.defer.enabled,
        max_defers: limits.max_defers.as_ref().map(|c| c.n),
        max_aliases: limits.max_aliases.as_ref().map(|c| c.n),
    };
    let errors = crate::pipeline::validation::fast::validate(schema, doc, &options)
        .into_iter()
        .map(|e| ValidationError {
            locations: e
                .locations
                .into_iter()
                .map(|(line, column)| Pos { line, column })
                .collect(),
            message: e.message,
            error_code: e.code,
        })
        .collect();
    Some(errors)
}
