use std::{collections::HashMap, sync::Arc};

use error::QueryPlanError;
use fetch::{error::FetchGraphError, fetch_graph::build_fetch_graph_from_query_tree};
use graphql_tools::parser::schema;
use petgraph::graph::NodeIndex;
use plan_nodes::{Planning, QueryPlan};
use query_plan::build_query_plan_from_fetch_graph;
use walker::{
    error::{Unreachable, WalkOperationError},
    fragment_groups::group_fragments,
    walk_operation,
};

use crate::query_planner::{
    ast::{
        operation::{OperationDefinition, VariableDefinition},
        selection_item::SelectionItem,
        selection_set::{InlineFragmentSelection, SelectionSet},
    },
    connectors::{expand::expand, ConnectorDefinitions, ConnectorLoadError},
    consumer_schema::ConsumerSchema,
    events::EventDefinitions,
    graph::{edge::PlannerOverrideContext, error::GraphError, Graph},
    planner::{best::find_best_combination, fetch::fetch_graph::FetchGraph},
    state::supergraph_state::SupergraphState,
    utils::cancellation::{CancellationError, CancellationToken},
};

pub mod best;
mod error;
pub mod fetch;
pub mod plan_nodes;
pub mod query_plan;
pub mod tree;
pub mod walker;

/// Moves entity calls to a later wave, when that doesn't make the plan longer, so they go in
/// one request with other calls to the same subgraph. Fewer requests, but a moved call can start
/// later than it would have: a batch waits for what all its calls wait for. With entity reuse
/// on, calls that could copy from each other aren't merged. Not in the router config.
pub const MERGE_ACROSS_WAVES: bool = true;

#[derive(Debug, Clone)]
pub struct QueryPlannerOptions {
    pub experimental_abstract_type_folding: bool,
    /// See `MERGE_ACROSS_WAVES`. The router always uses the const, tests can turn it off.
    pub merge_across_waves: bool,
    /// Whether to turn hard-coded argument values into variables.
    /// It's done during normalization, not by the planner.
    pub arguments_to_variables: bool,
    /// Find where entity fetches could copy entities already in the response, see
    /// `traffic_shaping.entity_reuse`. Off, plans have nothing to copy and
    /// planning skips that work.
    pub entity_reuse: bool,
    /// Accept `@defer` in operations and plan deferred fragments separately.
    /// Off by default.
    pub defer: bool,
    /// Plans can be shown to clients, `query_planner.allow_expose`. Only then is the text a
    /// deferred plan shows built and kept.
    pub allow_expose: bool,
    /// The most aliased `_entities` fields one entity request to a subgraph may carry.
    /// `None` means no limit: batches are never split, and all groups of contextual argument
    /// values go in one request.
    ///
    /// Values in `subgraph_max_aliases_per_request` take precedence for their subgraph.
    pub max_aliases_per_request: Option<usize>,
    /// Per-subgraph overrides of `max_aliases_per_request`, keyed by subgraph name.
    pub subgraph_max_aliases_per_request: HashMap<String, usize>,
}

impl Default for QueryPlannerOptions {
    fn default() -> Self {
        Self {
            experimental_abstract_type_folding: false,
            merge_across_waves: MERGE_ACROSS_WAVES,
            arguments_to_variables: true,
            entity_reuse: false,
            defer: false,
            allow_expose: false,
            max_aliases_per_request: None,
            subgraph_max_aliases_per_request: HashMap::new(),
        }
    }
}

impl QueryPlannerOptions {
    /// Returns the alias limit for the given subgraph, never less than 1. `usize::MAX` when
    /// unlimited.
    pub fn max_aliases_per_request(&self, subgraph_name: &str) -> usize {
        self.subgraph_max_aliases_per_request
            .get(subgraph_name)
            .copied()
            .or(self.max_aliases_per_request)
            .map_or(usize::MAX, |max| max.max(1))
    }
}

pub struct Planner {
    // `graph` borrows from the `Arc` below. Keep it first so it is dropped before its owner.
    graph: Graph<'static>,
    supergraph: Arc<SupergraphState>,
    pub consumer_schema: Arc<ConsumerSchema>,
    options: QueryPlannerOptions,
    /// Precompiled connector metadata (Apollo `@connect` / `@join__directive`), if any.
    pub(crate) connectors: Option<Arc<ConnectorDefinitions>>,
    pub(crate) events: EventDefinitions,
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum PlannerError {
    #[error("failed to initalize relations graph: {0}")]
    GraphInitError(#[from] GraphError),
    #[error("failed to locate operation to execute")]
    MissingOperationToExecute,
    #[error("walker failed to locate path: {0}")]
    PathLocatorError(#[from] WalkOperationError),
    #[error("failed to build fetch graph: {0}")]
    FailedToConstructFetchGraph(#[from] FetchGraphError),
    #[error("failed to build plan: {0}")]
    QueryPlanBuildFailed(#[from] QueryPlanError),
    #[error(transparent)]
    CancellationError(#[from] CancellationError),
}

impl From<ConnectorLoadError> for PlannerError {
    fn from(error: ConnectorLoadError) -> Self {
        Self::QueryPlanBuildFailed(QueryPlanError::Internal(error.to_string()))
    }
}

impl Planner {
    pub fn new_from_supergraph(
        parsed_supergraph: &schema::Document<'static, String>,
        options: QueryPlannerOptions,
    ) -> Result<Self, PlannerError> {
        let (state, connectors, events) = Self::prepare(parsed_supergraph)?;
        let mut planner = Self::new_from_supergraph_state(state, parsed_supergraph, options)?;
        planner.connectors = connectors.map(Arc::new);
        planner.events = events;
        Ok(planner)
    }

    /// Loads connectors from the supergraph and returns the planning state, with each connector
    /// expanded into its own synthetic subgraph, together with the connector metadata.
    pub fn prepare_supergraph_state(
        parsed_supergraph: &schema::Document<'static, String>,
    ) -> Result<(SupergraphState, Option<ConnectorDefinitions>), PlannerError> {
        let (state, connectors, _) = Self::prepare(parsed_supergraph)?;
        Ok((state, connectors))
    }

    fn prepare(
        parsed_supergraph: &schema::Document<'static, String>,
    ) -> Result<
        (
            SupergraphState,
            Option<ConnectorDefinitions>,
            EventDefinitions,
        ),
        PlannerError,
    > {
        let mut connectors = ConnectorDefinitions::from_supergraph(parsed_supergraph)?;
        // expansion can remove the original owner, even if it only linked connect
        let mut original = None;
        let events = EventDefinitions::load(parsed_supergraph, &mut original, connectors.as_ref())
            .map_err(|reason| {
                QueryPlanError::Internal(format!("invalid events declaration: {reason}"))
            })?;
        let state = if let Some(connectors) = connectors.as_mut() {
            let (expanded, synthetic) = expand(parsed_supergraph, connectors)?;
            connectors.synthetic = synthetic;
            SupergraphState::new(&expanded)
        } else {
            original.unwrap_or_else(|| SupergraphState::new(parsed_supergraph))
        };
        Ok((state, connectors, events))
    }

    /// Builds the planner from prepared state, using the document only for the consumer schema.
    /// Use [`Self::new_from_supergraph`] to expand connectors and load their execution metadata.
    pub fn new_from_supergraph_state(
        supergraph_state: SupergraphState,
        parsed_supergraph: &schema::Document<'static, String>,
        options: QueryPlannerOptions,
    ) -> Result<Self, PlannerError> {
        let supergraph = Arc::new(supergraph_state);
        let graph = Graph::graph_from_supergraph_state(&supergraph)?;

        // SAFETY: `graph` only borrows immutable data from `supergraph`. The Arc allocation is
        // stable when the Planner is moved, the graph is private, and field drop order drops the
        // graph before its owning Arc.
        let graph: Graph<'static> =
            unsafe { std::mem::transmute::<Graph<'_>, Graph<'static>>(graph) };

        let consumer_schema = ConsumerSchema::new_from_supergraph(parsed_supergraph, options.defer);

        Ok(Planner {
            graph,
            consumer_schema: Arc::new(consumer_schema),
            supergraph,
            options,
            connectors: None,
            events: Default::default(),
        })
    }

    /// Read-only on purpose: the graph borrows from it, swapping it would leave the graph
    /// pointing at a dropped one.
    #[inline]
    pub fn supergraph(&self) -> &Arc<SupergraphState> {
        &self.supergraph
    }

    #[inline]
    pub fn plan_from_normalized_operation(
        &self,
        normalized_operation: &OperationDefinition,
        override_context: PlannerOverrideContext,
        cancellation_token: &CancellationToken,
    ) -> Result<QueryPlan<Planning>, PlannerError> {
        // A field asked on a keyless interface can leave a subgraph only through the objects
        // that implement it, they have keys. When the walk gets stuck below one, it's asked on
        // each implementation instead and walked again, see `split_interface_fields`. Only an
        // operation that would fail otherwise pays for it.
        let mut split = None;
        loop {
            let operation = split.as_ref().unwrap_or(normalized_operation);
            let result = self.plan(operation, &override_context, cancellation_token);
            let next = match &result {
                Err(PlannerError::PathLocatorError(WalkOperationError::NoPathsFound(
                    Unreachable::Field {
                        type_name,
                        field_name,
                    },
                ))) => split_interface_fields(
                    &self.supergraph,
                    operation,
                    Stuck {
                        type_name,
                        field_name,
                    },
                ),
                _ => None,
            };
            match next {
                Some(next) => split = Some(next),
                None => return result,
            }
        }
    }

    fn plan(
        &self,
        normalized_operation: &OperationDefinition,
        override_context: &PlannerOverrideContext,
        cancellation_token: &CancellationToken,
    ) -> Result<QueryPlan<Planning>, PlannerError> {
        // normalization drops what never runs, like a mutation field under
        // `@include(if: $b) @skip(if: $b)`, and that can be everything: nothing to fetch then
        if normalized_operation.selection_set.is_empty() {
            return Ok(QueryPlan::empty());
        }
        // fragments planned once for several types, on a copy of the operation, see
        // `fragment_groups`
        let grouped = group_fragments(&self.graph, &self.supergraph, normalized_operation);
        let (normalized_operation, groups) = match &grouped {
            Some((operation, groups)) => (operation, Some(groups)),
            None => (normalized_operation, None),
        };
        let best_paths_per_leaf = walk_operation(
            &self.graph,
            &self.supergraph,
            override_context,
            normalized_operation,
            cancellation_token,
            groups,
        )?;
        let query_tree =
            find_best_combination(&self.graph, best_paths_per_leaf, cancellation_token)?;
        let mut fetch_graph = build_fetch_graph_from_query_tree(
            &self.graph,
            &self.supergraph,
            override_context,
            query_tree,
            normalized_operation,
            &self.options,
            cancellation_token,
        )?;
        add_variables_to_fetch_steps(&mut fetch_graph, &normalized_operation.variable_definitions)?;
        let query_plan = build_query_plan_from_fetch_graph(
            fetch_graph,
            &self.supergraph,
            &self.options,
            cancellation_token,
        )?;

        Ok(query_plan)
    }
}

/// The field the walk got stuck at, with the type the walker was at for it.
#[derive(Clone, Copy)]
struct Stuck<'a> {
    type_name: &'a str,
    field_name: &'a str,
}

/// A copy of `operation` where the field of a keyless interface nearest above `stuck`, or
/// `stuck` itself, is asked on each object that implements the interface instead:
/// `products { dimensions { weight } }` on `Product` becomes
/// `products { ... on Book { dimensions { weight } } ... on Magazine { dimensions { weight } } }`.
/// The objects have keys, so the walk can go to another subgraph through them. `None` when
/// there's no such field left to split.
fn split_interface_fields(
    supergraph: &SupergraphState,
    operation: &OperationDefinition,
    stuck: Stuck<'_>,
) -> Option<OperationDefinition> {
    let root = supergraph
        .root_type_name(operation.operation_kind.as_ref())
        .ok()?;
    let mut operation = operation.clone();
    split_in(supergraph, root, &mut operation.selection_set, stuck).then_some(operation)
}

fn split_in(
    supergraph: &SupergraphState,
    type_name: &str,
    selection_set: &mut SelectionSet,
    stuck: Stuck<'_>,
) -> bool {
    let definition = supergraph.definitions.get(type_name);
    // with a key or as an interface object, it has entity moves of its own
    let keyless_interface = definition.is_some_and(|definition| {
        definition.is_interface_type()
            && definition
                .join_types()
                .iter()
                .all(|join_type| join_type.key.is_none() && !join_type.is_interface_object)
    });
    let mut implementations: Vec<&String> = match keyless_interface {
        true => supergraph
            .all_possible_types(type_name)
            .map(|types| types.iter().collect())
            .unwrap_or_default(),
        false => Vec::new(),
    };
    implementations.sort();

    let mut changed = false;
    let items = std::mem::take(&mut selection_set.items);
    for mut item in items {
        match &mut item {
            SelectionItem::Field(field) => {
                // only the nearest field above `stuck` is split. Splitting every one above it
                // too copies the selection once per implementation at each level, and the
                // retry splits the next one up when the nearest wasn't enough.
                let split_below = definition
                    .and_then(|definition| definition.fields().get(&field.name))
                    .is_some_and(|field_definition| {
                        split_in(
                            supergraph,
                            field_definition.field_type.inner_type(),
                            &mut field.selections,
                            stuck,
                        )
                    });
                changed |= split_below;
                if !split_below
                    && !implementations.is_empty()
                    && field.name != "__typename"
                    && selects(supergraph, type_name, &item, stuck)
                {
                    changed = true;
                    for implementation in &implementations {
                        selection_set.items.push(SelectionItem::InlineFragment(
                            InlineFragmentSelection {
                                type_condition: implementation.to_string(),
                                selections: SelectionSet {
                                    items: vec![item.clone()],
                                },
                                skip_if: None,
                                include_if: None,
                                defer: None,
                            },
                        ));
                    }
                    continue;
                }
            }
            SelectionItem::InlineFragment(fragment) => {
                changed |= split_in(
                    supergraph,
                    &fragment.type_condition,
                    &mut fragment.selections,
                    stuck,
                );
            }
            SelectionItem::FragmentSpread(_) => {}
        }
        selection_set.items.push(item);
    }
    changed
}

/// Whether `item`, selected on `type_name`, is the field `stuck` is or has it somewhere below:
/// that field on the type the walker was at, or on one of its types or the other way around,
/// so not just any field with its name.
fn selects(
    supergraph: &SupergraphState,
    type_name: &str,
    item: &SelectionItem,
    stuck: Stuck<'_>,
) -> bool {
    match item {
        SelectionItem::Field(field) => {
            if field.name == stuck.field_name && same_object(supergraph, type_name, stuck.type_name)
            {
                return true;
            }
            let Some(field_type) = supergraph.field_return_type_name(type_name, &field.name) else {
                return false;
            };
            field
                .selections
                .items
                .iter()
                .any(|item| selects(supergraph, field_type, item, stuck))
        }
        SelectionItem::InlineFragment(fragment) => fragment
            .selections
            .items
            .iter()
            .any(|item| selects(supergraph, &fragment.type_condition, item, stuck)),
        SelectionItem::FragmentSpread(_) => false,
    }
}

/// Whether objects of `a` can be objects of `b`: the same type, or one is a type of the other.
fn same_object(supergraph: &SupergraphState, a: &str, b: &str) -> bool {
    a == b
        || supergraph
            .all_possible_types(a)
            .is_some_and(|types| types.contains(b))
        || supergraph
            .all_possible_types(b)
            .is_some_and(|types| types.contains(a))
}

pub fn add_variables_to_fetch_steps(
    graph: &mut FetchGraph,
    variables: &Option<Vec<VariableDefinition>>,
) -> Result<(), PlannerError> {
    let indices: Vec<NodeIndex> = graph.step_indices().collect();
    for node_index in indices {
        let step = graph.get_step_data_mut(node_index)?;
        if !step.context_variable_definitions.is_empty() {
            step.variable_usages.get_or_insert_default().extend(
                step.context_variable_definitions
                    .iter()
                    .map(|variable| variable.name.clone()),
            );
        }
        if let Some(usage) = &step.variable_usages {
            let mut relevant_variables = usage
                .iter()
                .filter_map(|used_var_name| {
                    variables
                        .iter()
                        .flatten()
                        .find(|op_var| op_var.name == *used_var_name)
                })
                .cloned()
                .collect::<Vec<_>>();
            relevant_variables.extend(step.context_variable_definitions.iter().cloned());
            if variables.is_some() || !relevant_variables.is_empty() {
                step.variable_definitions = Some(relevant_variables);
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{split_interface_fields, Stuck};
    use crate::query_planner::{
        ast::{normalization::normalize_operation, selection_item::SelectionItem},
        state::supergraph_state::SupergraphState,
        utils::parsing::{parse_operation, parse_schema},
    };

    /// The field the walk got stuck at is split only on its own type: a field of the same name
    /// on another type isn't it.
    #[test]
    fn split_only_for_the_stuck_field_on_its_type() {
        let sdl = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("fixture/tests/interface-value-type-explosion.supergraph.graphql"),
        )
        .unwrap();
        let supergraph = SupergraphState::new(&parse_schema(&sdl));
        let document = normalize_operation(
            &supergraph,
            &parse_operation("{ products { dimensions { weight } } }"),
            None,
        )
        .unwrap();
        let operation = document.executable_operation();
        let stuck = |type_name| Stuck {
            type_name,
            field_name: "weight",
        };

        let split = split_interface_fields(&supergraph, operation, stuck("ProductDimension"))
            .expect("`weight` of `ProductDimension` is below `products`");
        // `products { ... on Book { dimensions { weight } } ... on Magazine { .. } }`
        let [SelectionItem::Field(products)] = split.selection_set.items.as_slice() else {
            panic!("one root field");
        };
        let types: Vec<&str> = products
            .selections
            .items
            .iter()
            .map(|item| match item {
                SelectionItem::InlineFragment(fragment) => fragment.type_condition.as_str(),
                _ => panic!("only fragments under `products`"),
            })
            .collect();
        assert_eq!(types, ["Book", "Magazine"]);
        assert!(split_interface_fields(&supergraph, operation, stuck("Book")).is_none());
    }
}
