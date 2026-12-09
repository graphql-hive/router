use std::hash::{Hash, Hasher};
use std::sync::Arc;

use crate::executor::hooks::on_graphql_params::GraphQLParams;
use crate::executor::hooks::on_supergraph_load::SupergraphSnapshot;
use crate::executor::introspection::partition::partition_operation;
use crate::executor::projection::plan::ProjectionPlan;
use crate::executor::variables::VariableDefinition;
use crate::query_planner::ast::defer::ignore_defers;
use crate::query_planner::ast::normalization::arguments_to_variables::{
    arguments_to_variables, ExtractedVariable,
};
use crate::query_planner::ast::normalization::error::NormalizationError;
use crate::query_planner::ast::normalization::normalize_operation;
use crate::query_planner::ast::operation::OperationDefinition;
use crate::query_planner::ast::shrink::ShrinkMemory;
use crate::query_planner::planner::doc::Parsed;
use crate::query_planner::state::supergraph_state::OperationKind;
use crate::telemetry::logging::targets;
use crate::telemetry::traces::spans::graphql::{
    GraphQLNormalizeSpan, GraphQLSpanOperationIdentity,
};
use xxhash_rust::xxh3::Xxh3;

use crate::cache_state::{CacheHitMiss, EntryResultHitMissExt};
use crate::executor::operation_filter::OperationFilterOutput;
use crate::executor::response::graphql_error::GraphQLError;
use crate::pipeline::error::PipelineError;
use crate::pipeline::nullify::rebuilder::rebuild_nulled_operation;
use crate::pipeline::parser::GraphQLParserPayload;
use crate::pipeline::trie::Trie;
use crate::query_planner::fast::{client_document, has_literal_if};
use crate::schema_state::{RouterSupergraphRuntime, SchemaState};
use tracing::{debug, Instrument};

#[derive(Debug, Clone)]
pub struct GraphQLNormalizationPayload {
    /// The operation to execute, without introspection fields.
    pub operation_for_plan: Arc<OperationDefinition>,
    pub operation_for_plan_hash: u128,
    pub operation_for_introspection: Option<Arc<OperationDefinition>>,
    pub operation_for_introspection_hash: Option<u128>,
    pub normalized_operation_hash: u64,
    pub root_type_name: String,
    pub operation_kind: OperationKind,
    /// The old projection plan. Only operations the router answers itself read it, and they
    /// never take the shortcut (`skip_normalization`), which leaves it out.
    pub projection_plan: Option<Arc<ProjectionPlan>>,
    pub operation_identity: OperationIdentity,
    /// Values of the variables that hard-coded arguments were turned into.
    /// See `query_planner.arguments_to_variables` in the config.
    pub extracted_variables: Arc<Vec<ExtractedVariable>>,
    /// What coercion checks the request's variables against: the operation's own, then the
    /// extracted ones
    pub variable_definitions: Arc<[VariableDefinition]>,
    /// The client's text parsed, for what reads the operation's fields (authorization); only
    /// kept when something does
    pub parsed: Option<Arc<Parsed>>,
}

#[derive(Debug, Clone)]
pub struct OperationIdentity {
    pub name: Option<String>,
    pub operation_type: OperationKind,
    /// Hash of the original document sent to the router, by the client.
    pub client_document_hash: String,
}

impl<'a> From<&'a OperationIdentity> for GraphQLSpanOperationIdentity<'a> {
    fn from(op_id: &'a OperationIdentity) -> Self {
        GraphQLSpanOperationIdentity {
            name: op_id.name.as_deref(),
            operation_type: op_id.operation_type.as_str(),
            client_document_hash: &op_id.client_document_hash,
        }
    }
}

impl GraphQLNormalizationPayload {
    pub(crate) fn with_operation(
        &self,
        new_operation: OperationDefinition,
        new_projection_plan: Arc<ProjectionPlan>,
    ) -> Arc<GraphQLNormalizationPayload> {
        let hashes = hash_normalized_operation(
            &new_operation,
            self.operation_for_introspection.as_deref(),
            &self.extracted_variables,
        );

        Arc::new(GraphQLNormalizationPayload {
            operation_for_plan: Arc::new(new_operation),
            operation_for_plan_hash: hashes.operation_for_plan_hash,
            // These are cheap Arc clones
            operation_for_introspection: self.operation_for_introspection.clone(),
            operation_for_introspection_hash: hashes.operation_for_introspection_hash,
            normalized_operation_hash: hashes.combined_operation_hash,
            root_type_name: self.root_type_name.clone(),
            operation_kind: self.operation_kind.clone(),
            projection_plan: Some(new_projection_plan),
            operation_identity: self.operation_identity.clone(),
            extracted_variables: self.extracted_variables.clone(),
            variable_definitions: self.variable_definitions.clone(),
            parsed: self.parsed.clone(),
        })
    }
}

/// OperationFilterOutput is defined in the executor crate,
/// so we extend it, to have a nice API to produce a new GraphQLNormalizationPayload,
/// based on the filter output and the original payload.
// not ported to the new pipeline yet, see docs/design/fast-planner/port.md
#[allow(dead_code)]
pub(crate) trait FilterOutputExt<'exec> {
    fn apply_to(
        self,
        payload: &GraphQLNormalizationPayload,
    ) -> (Arc<GraphQLNormalizationPayload>, Vec<GraphQLError>);
}

impl<'exec> FilterOutputExt<'exec> for OperationFilterOutput<'exec> {
    fn apply_to(
        self,
        payload: &GraphQLNormalizationPayload,
    ) -> (Arc<GraphQLNormalizationPayload>, Vec<GraphQLError>) {
        let trie = Trie::from_paths(&self.rejected_paths);
        let new_op = rebuild_nulled_operation(&payload.operation_for_plan, &trie);
        let new_projection = payload
            .projection_plan
            .as_ref()
            .expect("filters run after full normalization")
            .rewrite(&trie);
        (payload.with_operation(new_op, new_projection), self.errors)
    }
}

pub fn hash_normalized_operation(
    operation_for_plan: &OperationDefinition,
    operation_for_introspection: Option<&OperationDefinition>,
    extracted_variables: &[ExtractedVariable],
) -> NormalizedOperationHashes {
    let operation_for_plan_hash = operation_for_plan.hash();
    let operation_for_introspection_hash =
        operation_for_introspection.map(OperationDefinition::hash);

    let mut hasher = Xxh3::new();
    operation_for_plan_hash.hash(&mut hasher);
    operation_for_introspection_hash.is_some().hash(&mut hasher);
    if let Some(hash) = operation_for_introspection_hash {
        hash.hash(&mut hasher);
    }
    // `{ user(id: "1") }` and `{ user(id: "2") }` share an operation once the ids are extracted,
    // so the values have to be in here too, or request dedupe would treat them as one request.
    extracted_variables.hash(&mut hasher);

    NormalizedOperationHashes {
        operation_for_plan_hash,
        operation_for_introspection_hash,
        combined_operation_hash: hasher.finish(),
    }
}

pub struct NormalizedOperationHashes {
    pub operation_for_plan_hash: u128,
    pub operation_for_introspection_hash: Option<u128>,
    pub combined_operation_hash: u64,
}

#[inline]
pub async fn normalize_request_with_cache(
    supergraph: &SupergraphSnapshot,
    runtime: &RouterSupergraphRuntime,
    schema_state: &SchemaState,
    graphql_params: &GraphQLParams,
    parser_payload: &GraphQLParserPayload,
    // nothing after this reads the normalized operation (plugins), so a fast plan's request can
    // skip normalization
    may_skip: bool,
    // authorization reads the operation's fields off its parse
    keep_parse: bool,
) -> Result<Arc<GraphQLNormalizationPayload>, PipelineError> {
    let metrics = &schema_state.telemetry_context.metrics;
    let normalize_cache_capture = metrics.cache.normalize.capture_request();
    let normalize_span = GraphQLNormalizeSpan::new();
    async {
        let cache_key = match &graphql_params.operation_name {
            Some(operation_name) => {
                let mut hasher = Xxh3::new();
                graphql_params.query.hash(&mut hasher);
                operation_name.hash(&mut hasher);
                hasher.finish()
            }
            None => parser_payload.cache_key,
        };

        runtime
            .normalize_cache
            .entry(cache_key)
            .or_try_insert_with::<_, NormalizationError>(async {
                if may_skip {
                    if let Some(payload) =
                        skip_normalization(supergraph, graphql_params, parser_payload, keep_parse)
                    {
                        return Ok(Arc::new(payload));
                    }
                }
                let doc = normalize_operation(
                    &supergraph.supergraph_state,
                    &parser_payload.parsed_operation,
                    graphql_params.operation_name.as_deref(),
                )?;

                debug!(
                    target: targets::GRAPHQL_NORMALIZATION,
                    operation_name = ?doc.operation_name,
                    result = %doc.operation,
                    "successfully normalized GraphQL operation"
                );

                let mut operation = doc.operation;
                // off, a supergraph that defines `@defer` itself gets it ignored, as before it
                // was supported
                if !supergraph.options.query_planner.defer {
                    ignore_defers(&mut operation);
                }
                let operation_kind = operation
                    .operation_kind
                    .clone()
                    .unwrap_or(OperationKind::Query);
                let (root_type_name, projection_plan) =
                    ProjectionPlan::from_operation(&operation, &supergraph.metadata);
                let root_type_name = root_type_name.to_string();
                let projection_plan = Arc::new(projection_plan);
                let mut partitioned_operation = partition_operation(operation);
                let extracted_variables = if supergraph.options.query_planner.arguments_to_variables
                {
                    arguments_to_variables(
                        &mut partitioned_operation.downstream_operation,
                        &supergraph.supergraph_state,
                    )
                } else {
                    Vec::new()
                };
                partitioned_operation.downstream_operation.shrink_memory();
                if let Some(operation) = &mut partitioned_operation.introspection_operation {
                    operation.shrink_memory();
                }

                let operation_for_plan = Arc::new(partitioned_operation.downstream_operation);
                let operation_for_introspection =
                    partitioned_operation.introspection_operation.map(Arc::new);

                let hashes = hash_normalized_operation(
                    &operation_for_plan,
                    operation_for_introspection.as_deref(),
                    &extracted_variables,
                );

                let payload = GraphQLNormalizationPayload {
                    root_type_name,
                    operation_kind,
                    projection_plan: Some(projection_plan),
                    operation_for_plan,
                    operation_for_plan_hash: hashes.operation_for_plan_hash,
                    operation_for_introspection,
                    operation_for_introspection_hash: hashes.operation_for_introspection_hash,
                    normalized_operation_hash: hashes.combined_operation_hash,
                    operation_identity: OperationIdentity {
                        name: doc.operation_name.clone(),
                        operation_type: parser_payload.operation_type.clone(),
                        client_document_hash: parser_payload.cache_key_string.clone(),
                    },
                    variable_definitions: variable_definitions(
                        graphql_params,
                        parser_payload,
                        &extracted_variables,
                    ),
                    extracted_variables: Arc::new(extracted_variables),
                    parsed: keep_parse
                        .then(|| parsed(graphql_params, parser_payload))
                        .flatten(),
                };

                Ok(Arc::new(payload))
            })
            .await
            .map_err(PipelineError::from)
            .into_result_with_hit_miss(|hit_miss| match hit_miss {
                CacheHitMiss::Hit => {
                    normalize_span.record_cache_hit(true);
                    normalize_cache_capture.finish_hit();
                }
                CacheHitMiss::Miss | CacheHitMiss::Error => {
                    normalize_span.record_cache_hit(false);
                    normalize_cache_capture.finish_miss();
                }
            })
    }
    .instrument(normalize_span.clone())
    .await
}

/// The payload for a request the fast planner plans, built from the client's document as it is.
/// Normalization inlines every fragment, and on a big operation that and the projection over
/// its result are most of a cold request.
fn skip_normalization(
    supergraph: &SupergraphSnapshot,
    graphql_params: &GraphQLParams,
    parser_payload: &GraphQLParserPayload,
    keep_parse: bool,
) -> Option<GraphQLNormalizationPayload> {
    // the override labels aren't known yet, and the plan depends on them
    if supergraph.fast_planner.has_labels() {
        return None;
    }
    let query = graphql_params.query.as_deref()?;
    // what the client's operation can't stand in for: `@defer` is looked up on the operation
    // with its fragments inlined, the router's AST keeps only variable `if:` conditions, and
    // subscriptions read the normalized operation
    if query.contains("@defer")
        || has_literal_if(query)
        || parser_payload.operation_type == OperationKind::Subscription
    {
        return None;
    }
    let document = client_document(&parser_payload.parsed_operation)?;
    let root_type_name = supergraph
        .supergraph_state
        .expect_root_type_name(document.operation.operation_kind.as_ref())
        .to_string();
    let operation = document.operation;
    // the operation alone doesn't say what its spreads hold, the client's text does
    let mut hasher = Xxh3::new();
    query.hash(&mut hasher);
    graphql_params.operation_name.hash(&mut hasher);
    let operation_for_plan_hash = hasher.digest128();
    Some(GraphQLNormalizationPayload {
        operation_kind: operation
            .operation_kind
            .clone()
            .unwrap_or(OperationKind::Query),
        operation_identity: OperationIdentity {
            name: graphql_params
                .operation_name
                .clone()
                .or_else(|| operation.name.clone()),
            operation_type: parser_payload.operation_type.clone(),
            client_document_hash: parser_payload.cache_key_string.clone(),
        },
        operation_for_plan: Arc::new(operation),
        operation_for_plan_hash,
        operation_for_introspection: None,
        operation_for_introspection_hash: None,
        normalized_operation_hash: operation_for_plan_hash as u64,
        root_type_name,
        projection_plan: None,
        extracted_variables: Arc::default(),
        variable_definitions: variable_definitions(graphql_params, parser_payload, &[]),
        parsed: keep_parse
            .then(|| parsed(graphql_params, parser_payload))
            .flatten(),
    })
}

/// The parse stage's parse when this request parsed the text, else the text parsed again (once
/// per operation, the payload is cached)
fn parsed(
    graphql_params: &GraphQLParams,
    parser_payload: &GraphQLParserPayload,
) -> Option<Arc<Parsed>> {
    let query = graphql_params.query.as_deref()?;
    if let Some(parsed) = parser_payload
        .fast_doc
        .as_ref()
        .filter(|p| p.text() == query)
    {
        return Some(parsed.clone());
    }
    Parsed::new(query.into()).ok().map(Arc::new)
}

/// The operation's variables from the parse stage's document when this request parsed the text,
/// else from graphql-tools' document (plugins may have changed it), then the extracted ones
fn variable_definitions(
    graphql_params: &GraphQLParams,
    parser_payload: &GraphQLParserPayload,
    extracted: &[ExtractedVariable],
) -> Arc<[VariableDefinition]> {
    let name = graphql_params.operation_name.as_deref();
    let shared = parser_payload
        .fast_doc
        .as_deref()
        .filter(|p| graphql_params.query.as_deref() == Some(p.text()));
    let mut definitions = match shared {
        Some(parsed) => VariableDefinition::of_doc(parsed.doc(), name),
        None => VariableDefinition::of_document(&parser_payload.parsed_operation, name),
    };
    definitions.extend(extracted.iter().map(|e| VariableDefinition {
        name: e.name.clone(),
        ty: e.ty.clone(),
        default: None,
    }));
    definitions.into()
}
