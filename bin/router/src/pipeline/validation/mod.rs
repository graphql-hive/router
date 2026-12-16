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
use crate::schema_state::SelectedSupergraph;
use crate::shared_state::RouterSharedState;
use crate::telemetry::logging::targets;
use crate::telemetry::traces::spans::graphql::GraphQLValidateSpan;
use crate::SchemaState;
pub use graphql_tools::validation as fast;
use tracing::{debug, warn, Instrument};
use xxhash_rust::xxh3::Xxh3;

/// An error that fails validation, from the router's own rules or a plugin's
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationError {
    pub locations: Vec<Pos>,
    pub message: String,
    /// goes to the error's `extensions.code`
    pub error_code: &'static str,
}

/// Where in the operation's text, both one-based
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pos {
    pub line: usize,
    pub column: usize,
}

#[inline]
pub async fn validate_operation_with_cache(
    supergraph: &SelectedSupergraph,
    schema_state: &SchemaState,
    app_state: &RouterSharedState,
    parser_payload: &GraphQLParserPayload,
    // the one the client asked for; `parser_payload` names the first in the document
    operation_name: Option<&str>,
    variables: &std::collections::HashMap<String, sonic_rs::Value>,
    plugin_req_state: &Option<PluginRequestState<'_>>,
) -> Result<Option<ntex::http::Response>, PipelineError> {
    let validate_span = GraphQLValidateSpan::new();

    async {
        let mut errors = None;
        let mut on_end_callbacks = vec![];
        let validation_schema = &supergraph.snapshot.schemas().consumer_schema;
        let doc = parser_payload.parsed.doc();
        let mut rules = Vec::new();
        let mut overridden = false;

        if let Some(plugin_req_state) = plugin_req_state {
            let mut start_payload = OnGraphQLValidationStartHookPayload {
                router_http_request: &plugin_req_state.router_http_request,
                context: &plugin_req_state.context,
                request_context: plugin_req_state
                    .request_context
                    .for_plugin::<hooks::OnGraphqlValidation>(),
                schema: validation_schema,
                doc,
                errors,
                metadata: &supergraph.snapshot.schemas().metadata,
                operation_name,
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

            errors = start_payload.errors;
            rules = start_payload.rules;
            overridden = errors.is_some();
        }

        let cache_key = {
            let mut hasher = Xxh3::new();
            validation_schema.hash.hash(&mut hasher);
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
                        Arc::new(fast_validation(supergraph, app_state, doc))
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

        // the plugins' rules, after the router's own; not cached, they may read the request.
        // They run on an invalid operation too, but not one whose fragments spread themselves
        // (walking it never ends), one nested too deep (walking it blows the stack) or one with
        // two fragments of the same name (the cycle check only looked at one of them).
        let unwalkable = errors
            .iter()
            .any(|e| matches!(e.error_code, "NoFragmentsCycle" | "UniqueFragmentNames"));
        let view = (!rules.is_empty() && !unwalkable)
            .then(|| {
                OperationView::unvalidated(
                    doc,
                    operation_name,
                    &supergraph.snapshot.schemas().metadata,
                    Some(variables),
                )
            })
            .flatten();
        if let Some(operation) = view {
            let schema = SchemaView::new(validation_schema.sdl());
            let mut found = Vec::new();
            for rule in &rules {
                rule(&operation, &schema, &mut found);
            }
            if !found.is_empty() {
                // the router's errors first
                let mut all = errors.to_vec();
                all.extend(found);
                errors = Arc::new(all);
            }
        }

        let had_end_callbacks = !on_end_callbacks.is_empty();
        if had_end_callbacks {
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

        // a plugin can stand in for the validation, but not for what the walks after it need
        if errors.is_empty() && (overridden || had_end_callbacks) {
            if let Err(why) = fast::walkable(doc) {
                let e = why.error();
                errors = Arc::new(vec![ValidationError {
                    locations: Vec::new(),
                    message: e.message,
                    error_code: e.code,
                }]);
            }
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
    doc: &crate::pipeline::validation::fast::doc::Doc,
) -> Vec<ValidationError> {
    let schema = &supergraph.snapshot.schemas().fast_validation;
    let config = app_state.router_config;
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
    crate::pipeline::validation::fast::validate(schema, doc, &options)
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
        .collect()
}
