use crate::executor::introspection::schema::SchemaMetadata;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use crate::executor::hooks::on_graphql_params::GraphQLParams;
use crate::executor::hooks::on_graphql_parse::{
    OnGraphQLParseEndHookPayload, OnGraphQLParseStartHookPayload,
};
use crate::executor::plugin_context::PluginRequestState;
use crate::executor::plugin_trait::{CacheHint, EndControlFlow, StartControlFlow};
use crate::executor::plugins::hooks;
use crate::query_planner::planner::doc::Parsed;
use crate::query_planner::state::supergraph_state::OperationKind;
use crate::query_planner::utils::parsing::{
    safe_parse_operation, safe_parse_operation_with_token_limit, shrink_parsed_operation,
};
use crate::telemetry::logging::targets;
use crate::telemetry::traces::spans::graphql::{GraphQLParseSpan, GraphQLSpanOperationIdentity};
use combine::easy::Info;
use graphql_tools::parser::minify_query;
use graphql_tools::parser::query::{Definition, Document, OperationDefinition};
use graphql_tools::validation::utils::ValidationError;
use hive_console_sdk::agent::utils::normalize_operation as hive_sdk_normalize_operation;
use xxhash_rust::xxh3::Xxh3;

use crate::cache_state::{CacheHitMiss, EntryResultHitMissExt};
use crate::pipeline::error::{InternalPipelineError, ParserCacheError, PipelineError};
use crate::pipeline::execution_request::GetQueryStr;
use crate::shared_state::RouterSharedState;
use tracing::{debug, error, warn, Instrument};

#[derive(Clone)]
pub struct ParseCacheEntry {
    document: Arc<Document<'static, String>>,
    document_minified_string: Arc<String>,
    hive_operation_hash: Arc<String>,
}

impl ParseCacheEntry {
    #[inline]
    pub fn try_new(
        parsed_arc: Arc<Document<'static, String>>,
        query_str: &str,
    ) -> Result<Self, PipelineError> {
        let minified_arc = {
            Arc::new(minify_query(query_str).map_err(|err| {
                error!(target: targets::GRAPHQL_PARSING, error = ?err, "failed to minify parsed GraphQL operation");
                InternalPipelineError::FailedToMinifyParsedOperation(err.to_string())
            })?)
        };
        let hive_normalized_operation = hive_sdk_normalize_operation(&parsed_arc);
        let hive_minified =
            minify_query(hive_normalized_operation.to_string().as_ref()).map_err(|err| {
                error!(
                    target: targets::GRAPHQL_PARSING,
                    error = ?err,
                    "failed to minify GraphQL operation normalized for Hive SDK"
                );
                InternalPipelineError::FailedToMinifyParsedOperation(err.to_string())
            })?;
        Ok(ParseCacheEntry {
            document: parsed_arc,
            document_minified_string: minified_arc,
            hive_operation_hash: Arc::new(format!("{:x}", md5::compute(hive_minified))),
        })
    }
}

#[derive(Debug)]
pub struct GraphQLParserPayload {
    pub parsed_operation: Arc<Document<'static, String>>,
    pub minified_document: Arc<String>,
    pub operation_name: Option<String>,
    pub operation_type: OperationKind,
    pub cache_key: u64,
    pub cache_key_string: String,
    pub hive_operation_hash: Arc<String>,
    /// The planner's parse of the text, when this request parsed it (a parse cache miss, no
    /// plugins): validation and the planner read it instead of parsing again
    pub fast_doc: Option<Arc<Parsed>>,
}

impl<'a> From<&'a GraphQLParserPayload> for GraphQLSpanOperationIdentity<'a> {
    fn from(op_id: &'a GraphQLParserPayload) -> Self {
        GraphQLSpanOperationIdentity {
            name: op_id.operation_name.as_deref(),
            operation_type: op_id.operation_type.as_str(),
            client_document_hash: &op_id.cache_key_string,
        }
    }
}
pub enum ParseResult {
    Payload(GraphQLParserPayload),
    EarlyResponse(ntex::http::Response),
}

#[inline]
pub async fn parse_operation_with_cache(
    app_state: &RouterSharedState,
    graphql_params: &GraphQLParams,
    plugin_req_state: &Option<PluginRequestState<'_>>,
    // the schema the parse end hooks' operation view reads types from
    metadata: &Arc<SchemaMetadata>,
) -> Result<ParseResult, PipelineError> {
    let parse_span = GraphQLParseSpan::new();

    async {
        let mut on_end_callbacks = vec![];
        if let Some(plugin_req_state) = plugin_req_state {
            let mut start_payload = OnGraphQLParseStartHookPayload {
                router_http_request: &plugin_req_state.router_http_request,
                context: &plugin_req_state.context,
                request_context: plugin_req_state
                    .request_context
                    .for_plugin::<hooks::OnGraphqlParse>(),
                graphql_params,
            };
            for plugin in plugin_req_state.plugins.as_ref() {
                let result = plugin.on_graphql_parse(start_payload).await;
                start_payload = result.payload;
                match result.control_flow {
                    StartControlFlow::Proceed => {
                        // continue to next plugin
                    }
                    StartControlFlow::EndWithResponse(response) => {
                        debug!(target: targets::GRAPHQL_PARSING, "plugin returned early response during parsing phase");

                        return Ok(ParseResult::EarlyResponse(response));
                    }
                    StartControlFlow::OnEnd(callback) => {
                        // store the callback to be called later
                        on_end_callbacks.push(callback);
                    }
                }
            }
        }

        let metrics = &app_state.telemetry_context.metrics;
        let parse_cache_capture = metrics.cache.parse.capture_request();
        let cache_key = {
            let mut hasher = Xxh3::new();
            graphql_params.query.hash(&mut hasher);
            hasher.finish()
        };

        let mut cache_hint = CacheHint::Hit;

        let query_str = graphql_params.get_query()?;

        let mut fast_doc = None;
        let parse_cache_item = app_state
            .parse_cache
            .entry(cache_key)
            .or_try_insert_with::<_, ParserCacheError>(async {
                let parsed = match fast_parse(app_state, query_str) {
                    Some((parsed, doc)) => {
                        fast_doc = Some(doc);
                        parsed
                    }
                    None => graphql_tools_parse(app_state, query_str)?,
                };
                let parsed_arc = Arc::new(parsed);
                let minified_arc = Arc::new(minify_query(query_str).map_err(|err| {
                    error!(target: targets::GRAPHQL_PARSING, error = ?err, "failed to minify parsed GraphQL operation");

                    ParserCacheError::MinifyError(err.to_string())
                })?);
                let hive_normalized_operation = hive_sdk_normalize_operation(&parsed_arc);
                let hive_minified = minify_query(hive_normalized_operation.to_string().as_ref())
                    .map_err(|err| {
                        error!(target: targets::GRAPHQL_PARSING, error = ?err, "failed to minify GraphQL operation normalized for Hive SDK");

                        ParserCacheError::MinifyError(err.to_string())
                    })?;

                Ok(ParseCacheEntry {
                    document: parsed_arc,
                    document_minified_string: minified_arc,
                    hive_operation_hash: Arc::new(format!("{:x}", md5::compute(hive_minified))),
                })
            })
            .await
            .map_err(PipelineError::from)
            .into_result_with_hit_miss(|hit_miss| match hit_miss {
                CacheHitMiss::Hit => {
                    parse_span.record_cache_hit(true);
                    parse_cache_capture.finish_hit();
                }
                CacheHitMiss::Miss | CacheHitMiss::Error => {
                    cache_hint = CacheHint::Miss;
                    parse_span.record_cache_hit(false);
                    parse_cache_capture.finish_miss();
                }
            })?;

        let mut parsed_operation = parse_cache_item.document;

        if !on_end_callbacks.is_empty() {
            let mut end_payload = OnGraphQLParseEndHookPayload {
                document: parsed_operation,
                cache_hint,
                request_context: plugin_req_state
                    .as_ref()
                    .map(|state| state.request_context.for_plugin::<hooks::OnGraphqlParse>())
                    .unwrap(),
                metadata: Arc::clone(metadata),
                operation_name: graphql_params.operation_name.clone(),
                variables: graphql_params.variables.clone(),
            };
            for callback in on_end_callbacks {
                let result = callback(end_payload);
                end_payload = result.payload;
                match result.control_flow {
                    EndControlFlow::Proceed => {
                        // continue to next callback
                    }
                    EndControlFlow::EndWithResponse(response) => {
                      debug!(target: targets::GRAPHQL_PARSING, "plugin returned early response during parsing phase (on-end)");

                        return Ok(ParseResult::EarlyResponse(response));
                    }
                }
            }
            // Give the ownership back to variables
            parsed_operation = end_payload.document;
        }

        let cache_key_string = cache_key.to_string();

        let (operation_type, operation_name) =
            match parsed_operation
                .definitions
                .iter()
                .find_map(|def| match def {
                    Definition::Operation(op) => Some(op),
                    _ => None,
                }) {
                Some(OperationDefinition::Query(def)) => (
                    OperationKind::Query,
                    def.name.as_ref().map(|s| s.to_string()),
                ),
                Some(OperationDefinition::Mutation(def)) => (
                    OperationKind::Mutation,
                    def.name.as_ref().map(|s| s.to_string()),
                ),
                Some(OperationDefinition::Subscription(def)) => (
                    OperationKind::Subscription,
                    def.name.as_ref().map(|s| s.to_string()),
                ),
                Some(OperationDefinition::SelectionSet(_)) => (OperationKind::Query, None),
                None => {
                    // This should not happen as we must have at least one operation definition
                    // but just in case, we handle it gracefully,
                    // the error will be caught later in the pipeline, specifically in the validation stage
                    (OperationKind::Query, None)
                }
            };

        let payload = GraphQLParserPayload {
            parsed_operation,
            minified_document: parse_cache_item.document_minified_string,
            operation_name,
            operation_type,
            cache_key,
            cache_key_string,
            hive_operation_hash: parse_cache_item.hive_operation_hash.clone(),
            fast_doc,
        };

        parse_span.record_operation_identity((&payload).into());

        Ok(ParseResult::Payload(payload))
    }
    .instrument(parse_span.clone())
    .await
}

/// The graphql-tools document from the planner's lexer, when no plugins are registered (their hooks
/// take graphql-tools types) and no token limit is set (graphql-tools' parser counts the tokens).
/// `None` sends the text to graphql-tools, which gives the parse error.
fn fast_parse(
    app_state: &RouterSharedState,
    query: &str,
) -> Option<(Document<'static, String>, Arc<Parsed>)> {
    if app_state.plugins.is_some() || app_state.router_config.limits.max_tokens.is_some() {
        return None;
    }
    let parsed = Parsed::new(query.into()).ok()?;
    let document = crate::pipeline::validation::fast::to_graphql_tools(parsed.doc());
    Some((document, Arc::new(parsed)))
}

fn graphql_tools_parse(
    app_state: &RouterSharedState,
    query_str: &str,
) -> Result<Document<'static, String>, ParserCacheError> {
    let mut parsed = match app_state.router_config.limits.max_tokens.as_ref() {
        Some(cfg) => safe_parse_operation_with_token_limit(query_str, cfg.n),
        _ => safe_parse_operation(query_str),
    }
    .map_err(|err| {
        if let Some(combine::stream::easy::Error::Message(Info::Static(msg))) = err.0.errors.first()
        {
            if *msg == "Token limit exceeded" {
                warn!(target: targets::GRAPHQL_PARSING, "token limit exceeded");

                return ParserCacheError::ValidationErrors(
                    vec![ValidationError {
                        locations: vec![err.0.position],
                        message: "Token limit exceeded.".to_string(),
                        error_code: "TOKEN_LIMIT_EXCEEDED",
                    }]
                    .into(),
                );
            }
        }

        debug!(target: targets::GRAPHQL_PARSING, error = ?err, "failed to parse GraphQL operation");

        ParserCacheError::ParseError(Arc::new(err))
    })?;
    shrink_parsed_operation(&mut parsed);
    Ok(parsed)
}
