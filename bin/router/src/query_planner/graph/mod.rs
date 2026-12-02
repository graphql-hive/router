pub(crate) mod edge;
pub(crate) mod error;
pub(crate) mod node;
mod provided;

pub use self::edge::PERCENTAGE_SCALE_FACTOR;
pub use self::edge::{OverrideLabel, PlannerOverrideContext};

mod tests;

use ahash::{HashMap, HashMapExt, HashSet, HashSetExt};
use std::{
    collections::{hash_map::Entry, BTreeMap},
    fmt::{Debug, Display},
    sync::Arc,
};

use super::graph::{
    edge::{ContextArgument, Edge, EdgeReference},
    node::{Node, SubgraphType},
    provided::Provided,
};
use crate::query_planner::planner::walker::utils::get_entrypoints;
use crate::query_planner::{
    ast::{
        selection_item::SelectionItem,
        selection_set::{InlineFragmentSelection, SelectionSet},
        type_aware_selection::TypeAwareSelection,
    },
    federation_spec::{
        demand_control::{CostDirective, ListSizeDirective},
        directives::{
            AuthenticatedDirective, JoinFieldDirective, JoinImplementsDirective, JoinTypeDirective,
            PolicyDirective, RequiresScopesDirective,
        },
        CachedFederationRules, FederationRules,
    },
    graph::node::{NarrowedFieldData, SubgraphTypeSpecialization, UnionMembersData},
    state::supergraph_state::{
        OperationKind, SubgraphName as ResolvedSubgraphName, SupergraphDefinition, SupergraphField,
        SupergraphObjectType, SupergraphState, SupergraphStateError, TypeNode,
    },
};
use error::GraphError;
use graphql_tools::parser::query::{
    Selection as QuerySelection, SelectionSet as QuerySelectionSet,
    TypeCondition as QueryTypeCondition,
};
use petgraph::{
    dot::Dot,
    graph::{EdgeIndex, NodeIndex},
    visit::EdgeRef,
    Directed, Direction, Graph as Petgraph,
};
use tracing::{instrument, trace};

type InnerGraph<'graph> = Petgraph<Node<'graph>, Edge<'graph>, Directed>;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct SubgraphNodeKey<'state> {
    type_name: &'state str,
    graph_id: &'state str,
}

#[derive(Default)]
struct GraphBuildContext<'state> {
    resolved_graph_ids: HashMap<&'state str, ResolvedSubgraphName>,
    subgraph_nodes: HashMap<SubgraphNodeKey<'state>, NodeIndex>,
    /// The tails of narrowed fields, see `Graph::copy_narrowed_edges`.
    narrowed: Vec<Narrowed<'state>>,
}

/// A narrowed field's tail, see `SubgraphTypeSpecialization::Narrowed`.
struct Narrowed<'state> {
    tail: NodeIndex,
    /// The interface's own node in that subgraph
    plain: NodeIndex,
    /// The type the field returns there, and its node
    to: &'state str,
    to_node: NodeIndex,
}

impl<'state> GraphBuildContext<'state> {
    fn resolve_graph_id(
        &mut self,
        state: &SupergraphState,
        graph_id: &'state str,
    ) -> Result<&ResolvedSubgraphName, GraphError> {
        if !self.resolved_graph_ids.contains_key(graph_id) {
            self.resolved_graph_ids
                .insert(graph_id, state.resolve_graph_id(graph_id)?);
        }

        Ok(self
            .resolved_graph_ids
            .get(graph_id)
            .expect("resolved graph ID should be cached"))
    }
}

#[derive(Debug, Default)]
pub struct Graph<'graph> {
    pub graph: InnerGraph<'graph>,
    pub query_root: NodeIndex,
    pub mutation_root: Option<NodeIndex>,
    pub subscription_root: Option<NodeIndex>,
    node_to_index: HashMap<Node<'graph>, NodeIndex>,
    /// The edges `upsert_edge` added, by head and tail, only while building. `push_edge`
    /// never adds one like them, so they're the only ones to look through.
    upserted: HashMap<(NodeIndex, NodeIndex), Vec<EdgeIndex>>,
    /// The field and entity moves out of every node, see `EdgeIndexes`.
    edge_indexes: EdgeIndexes,
    /// Whether a field takes an argument from `@fromContext`. Resolving one looks up the path for
    /// the ancestor that sets it, so a search from one spot can't be reused at another. Set
    /// once the edges are indexed, read through `has_context_arguments`.
    has_context_arguments: bool,
    /// Object types the planner can't tell apart, see `interchangeable_types`, by the group
    /// they're in. Only types that share a group with another are here.
    pub(crate) type_groups: HashMap<&'graph str, u32>,
    /// What decides how each object type that could share a group is planned, field by field,
    /// see `interchangeable_for`.
    pub(crate) type_profiles: HashMap<&'graph str, TypeProfile<'graph>>,
    /// What each field's `@requires` needs, by type and field: the fields, when it's only plain
    /// ones like `"price currency"`, or `None`. Only fields with `@requires` are here.
    pub(crate) required_fields: RequiredFields<'graph>,
    /// The object types each subgraph can return for a field one subgraph narrows, by type and
    /// field, then subgraph: `Book` for `media: [Book]`, `Book` and `Movie` for `[Media]`. Only
    /// narrowed fields are here, see `returned_by_narrowed_fields`. Which of them a field holds
    /// depends on the subgraphs an operation can take for it, the walker works that out.
    pub(crate) narrowed_fields: NarrowedFields<'graph>,
}

impl<'graph> Graph<'graph> {
    fn needs_output_traversal(definition: &SupergraphDefinition) -> bool {
        matches!(
            definition,
            SupergraphDefinition::Object(_)
                | SupergraphDefinition::Interface(_)
                | SupergraphDefinition::Union(_)
        )
    }

    fn can_have_entity_moves(definition: &SupergraphDefinition) -> bool {
        matches!(
            definition,
            SupergraphDefinition::Object(_) | SupergraphDefinition::Interface(_)
        )
    }

    fn is_leaf_output_type(state: &SupergraphState, type_name: &str) -> bool {
        state.is_scalar_type(type_name)
            || state
                .definitions
                .get(type_name)
                .is_some_and(|definition| matches!(definition, SupergraphDefinition::Enum(_)))
    }

    #[instrument(level = "trace", skip(supergraph_state))]
    pub fn graph_from_supergraph_state(
        supergraph_state: &'graph SupergraphState,
    ) -> Result<Self, GraphError> {
        let mut instance = Graph {
            node_to_index: HashMap::new(),
            graph: InnerGraph::new(),
            ..Default::default()
        };

        instance.build_graph(supergraph_state)?;
        instance.upserted = HashMap::new();
        instance.index_edges();
        (instance.type_groups, instance.type_profiles) = interchangeable_types(supergraph_state);
        instance.required_fields = required_fields(supergraph_state);

        for node in instance.graph.node_weights_mut() {
            if let Node::SubgraphType(subgraph_type) = node {
                let name = &subgraph_type.subgraph.0;
                subgraph_type.subgraph_index = supergraph_state
                    .subgraph_index(name)
                    .ok_or_else(|| SupergraphStateError::SubgraphNotFound(name.clone()))?;
            }
        }

        Ok(instance)
    }

    /// Whether `a` and `b` are object types the planner can't tell apart, see
    /// `interchangeable_types`.
    pub(crate) fn interchangeable(&self, a: &str, b: &str) -> bool {
        match (self.type_groups.get(a), self.type_groups.get(b)) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        }
    }

    /// Whether the planner plans `fields` on `a` and on `b` the same way, from objects in
    /// `subgraphs`: interchangeable types, or for these fields, types that every subgraph keys
    /// the same way, in the same interfaces and unions where both are, with the same
    /// `@join__field`s for each of these fields, and in each of `subgraphs`. A subgraph only one
    /// of them is in then has none of these fields, and with one key everywhere, no path goes
    /// through it.
    pub(crate) fn interchangeable_for<'f>(
        &self,
        a: &str,
        b: &str,
        mut fields: impl Iterator<Item = &'f str>,
        mut subgraphs: impl Iterator<Item = &'f str>,
    ) -> bool {
        if self.interchangeable(a, b) {
            return true;
        }
        let (Some(a), Some(b)) = (self.type_profiles.get(a), self.type_profiles.get(b)) else {
            return false;
        };
        let same_field = |field: &str| {
            field == "__typename"
                || matches!((a.fields.get(field), b.fields.get(field)), (Some(a), Some(b)) if a == b)
        };
        if a.key != b.key {
            return false;
        }
        // the key gets read the same way for both, so the objects leave a subgraph the same
        if !a.key.iter().map(String::as_str).all(same_field) {
            return false;
        }
        // where both are, the same interfaces and unions, and entity calls go in the same way
        let differ_somewhere = a.subgraphs.iter().any(|(subgraph, profile)| {
            b.subgraphs
                .get(subgraph)
                .is_some_and(|theirs| theirs != profile)
        });
        if differ_somewhere {
            return false;
        }
        if !subgraphs.all(|subgraph| {
            a.subgraphs.contains_key(subgraph) && b.subgraphs.contains_key(subgraph)
        }) {
            return false;
        }
        fields.all(same_field)
    }

    /// Fills `edge_indexes`, keeping the order `edges_from` gives.
    fn index_edges(&mut self) {
        let mut indexes = EdgeIndexes {
            starts: Vec::with_capacity(self.graph.node_count() + 1),
            edges: Vec::with_capacity(self.graph.edge_count()),
        };
        let mut entity_moves = Vec::new();
        let mut has_context_arguments = false;
        for node in self.graph.node_indices() {
            let fields_start = indexes.edges.len();
            for edge in self.edges_from(node) {
                match edge.weight() {
                    Edge::FieldMove(field) => {
                        has_context_arguments |= !field.context_arguments.is_empty();
                        indexes.edges.push((name_hash(field.name), edge.id()))
                    }
                    Edge::ReentryMove(reentry) => {
                        indexes.edges.push((name_hash(&reentry.name), edge.id()))
                    }
                    // they have no name, see `EdgeIndexes::edges`
                    Edge::EntityMove(_) | Edge::InterfaceObjectTypeMove(_) => {
                        entity_moves.push((NO_NAME, edge.id()))
                    }
                    _ => {}
                }
            }
            // stable, so the edges of one field keep their order
            indexes.edges[fields_start..].sort_by_key(|(hash, _)| *hash);
            let entities_start = indexes.edges.len();
            indexes.edges.append(&mut entity_moves);
            indexes
                .starts
                .push((fields_start as u32, entities_start as u32));
        }
        let end = indexes.edges.len() as u32;
        indexes.starts.push((end, end));
        self.edge_indexes = indexes;
        self.has_context_arguments = has_context_arguments;
    }

    /// The field and re-entry moves out of `node` to the field `name`, like going through
    /// `edges_from` for them.
    pub fn field_edges_from<'s, 'n>(
        &'s self,
        node: NodeIndex,
        name: &'n str,
    ) -> impl Iterator<Item = EdgeReference<'s>> + 'n
    where
        's: 'n,
    {
        let hash = name_hash(name);
        let fields = self.edge_indexes.fields(node);
        let first = fields.partition_point(|(other, _)| *other < hash);
        fields[first..]
            .iter()
            .take_while(move |(other, _)| *other == hash)
            .map(|(_, index)| self.edge_reference(*index))
            .filter(move |edge| match edge.weight() {
                Edge::FieldMove(field) => field.name == name,
                Edge::ReentryMove(reentry) => reentry.name == name,
                _ => false,
            })
    }

    /// Whether the field `name` of the abstract type at `node` can be read there for an object of
    /// `type_name`. Not when `type_name` is one of its types in that subgraph but doesn't resolve
    /// the field itself, like when it's `@external` there, or `@override` moved it to another
    /// subgraph for this request: the interface has the field, but that type's objects don't.
    /// Anything else, `node` decides alone.
    pub fn field_resolvable_for(
        &self,
        node: NodeIndex,
        type_name: &str,
        name: &str,
        override_context: &PlannerOverrideContext,
    ) -> bool {
        let member = self.edges_from(node).find_map(|edge| match edge.weight() {
            Edge::AbstractMove(member) if *member == type_name => Some(edge.target()),
            _ => None,
        });
        member.is_none_or(|member| {
            self.field_edges_from(member, name)
                .any(|edge| edge.weight().satisfies_override_rules(override_context))
        })
    }

    /// The entity and interface object moves out of `node`, like going through `edges_from` for
    /// them.
    pub fn entity_moves_from(&self, node: NodeIndex) -> impl Iterator<Item = EdgeReference<'_>> {
        self.edge_indexes
            .entity_moves(node)
            .map(|index| self.edge_reference(index))
    }

    /// Whether a field anywhere in the graph takes an argument from `@fromContext`.
    pub(crate) fn has_context_arguments(&self) -> bool {
        self.has_context_arguments
    }

    pub(crate) fn edge_reference(&self, index: EdgeIndex) -> EdgeReference<'_> {
        // `edge_references().nth(..)` goes through every edge before it, petgraph's iterator
        // has no shortcut for `nth`
        EdgeReference::new(index, &self.graph.raw_edges()[index.index()])
    }

    pub fn node(&self, node_index: NodeIndex) -> Result<&Node<'_>, GraphError> {
        self.graph
            .node_weight(node_index)
            .ok_or(GraphError::NodeNotFound(node_index))
    }

    pub fn edge(&self, edge_index: EdgeIndex) -> Result<&Edge<'graph>, GraphError> {
        self.graph
            .edge_weight(edge_index)
            .ok_or(GraphError::EdgeNotFound(edge_index))
    }

    pub fn get_edge_head(&self, edge_index: &EdgeIndex) -> Result<NodeIndex, GraphError> {
        self.graph
            .edge_endpoints(*edge_index)
            .ok_or(GraphError::EdgeNotFound(*edge_index))
            .map(|v| v.0)
    }

    pub fn get_edge_tail(&self, edge_index: &EdgeIndex) -> Result<NodeIndex, GraphError> {
        self.graph
            .edge_endpoints(*edge_index)
            .ok_or(GraphError::EdgeNotFound(*edge_index))
            .map(|v| v.1)
    }

    #[instrument(level = "trace", skip(self, state))]
    fn build_graph(&mut self, state: &'graph SupergraphState) -> Result<(), GraphError> {
        trace!(
            "Building graph for supergraph with {} definitions",
            state.definitions.len()
        );

        let mut build_context = GraphBuildContext::default();
        let mut cached_rules = CachedFederationRules::default();

        self.build_root_nodes(state)?;
        self.link_root_edges(state, &mut build_context)?;
        let provides = self.build_field_edges(state, &mut build_context, &mut cached_rules)?;
        self.build_interface_implementation_edges(state, &mut build_context)?;
        self.build_entity_reference_edges(state, &mut build_context, &mut cached_rules)?;
        self.copy_narrowed_edges(state, std::mem::take(&mut build_context.narrowed));
        // before `@provides` copies, they'd leave out the types a path doesn't provide
        self.narrowed_fields = self.returned_by_narrowed_fields(state);
        self.build_provides_edges(state, provides)?;

        Ok(())
    }

    /// Gives each narrowed field's tail its edges, once they're all built. Its fields are the
    /// interface's ones the type the field returns there has, read on that type's node: the
    /// subgraph may define the interface without the type implementing it, or not define it at
    /// all. From the interface's own node there, if it has one, the entity moves, the selfie,
    /// which stays on the tail, and of its moves to the types that implement it only the ones to
    /// the type the field returns, or to the types it takes in when it's an interface too.
    ///
    /// Without such a move, the tail gets the moves of the narrowed type's own node to its
    /// types, or the move to that type when it's an object. No selfie on the interface without
    /// it: `... on Media` can't go to a subgraph without `Media`. When the field returns an
    /// interface or a union there, the tail gets a selfie on that one instead: every object
    /// there is one, so `... on Readable @skip(if: $v)` keeps a fragment's condition.
    fn copy_narrowed_edges(
        &mut self,
        state: &'graph SupergraphState,
        narrowed: Vec<Narrowed<'graph>>,
    ) {
        for Narrowed {
            tail,
            plain,
            to,
            to_node,
        } in narrowed
        {
            let possible = state.all_possible_types(to);
            let mut edges: Vec<(NodeIndex, Edge<'graph>)> = self
                .graph
                .edges(plain)
                .filter(|edge| match edge.weight() {
                    Edge::AbstractMove(name) => {
                        *name == to || possible.is_some_and(|types| types.contains(*name))
                    }
                    Edge::FieldMove(_) => false,
                    _ => true,
                })
                .map(|edge| {
                    // the selfie stays on the narrowed node
                    let target = match edge.weight() {
                        Edge::Selfie(_) => tail,
                        _ => edge.target(),
                    };
                    (target, edge.weight().clone())
                })
                .collect();
            // the interface's fields, read on the type the field returns there. A field that
            // returns the interface, like `next: Media`, leads to the interface's own node: it
            // isn't narrowed
            let interface = self.graph[tail].name_str();
            let interface_fields = state
                .definitions
                .get(interface)
                .map(|definition| definition.fields());
            edges.extend(
                self.graph
                    .edges(to_node)
                    .filter(|edge| match edge.weight() {
                        Edge::FieldMove(field) => {
                            field.name == "__typename"
                                || interface_fields
                                    .is_some_and(|fields| fields.contains_key(field.name))
                        }
                        _ => false,
                    })
                    .map(|edge| (edge.target(), edge.weight().clone())),
            );
            if !edges
                .iter()
                .any(|(_, edge)| matches!(edge, Edge::AbstractMove(_)))
            {
                let moves: Vec<(NodeIndex, Edge<'graph>)> = self
                    .graph
                    .edges(to_node)
                    .filter(|edge| matches!(edge.weight(), Edge::AbstractMove(_)))
                    .map(|edge| (edge.target(), edge.weight().clone()))
                    .collect();
                if moves.is_empty() {
                    edges.push((to_node, Edge::AbstractMove(to)));
                } else {
                    edges.extend(moves);
                }
            }
            let returns_abstract = matches!(
                state.definitions.get(to),
                Some(SupergraphDefinition::Interface(_) | SupergraphDefinition::Union(_))
            );
            if returns_abstract
                && !edges
                    .iter()
                    .any(|(_, edge)| matches!(edge, Edge::Selfie(_)))
            {
                edges.push((tail, Edge::Selfie(to)));
            }
            for (target, edge) in edges {
                self.push_edge(tail, target, edge);
            }
        }
    }

    /// For each field a subgraph narrows, the object types each subgraph that resolves it can
    /// return there, read off the moves out of the field's tail. A tail with no moves, like an
    /// `@interfaceObject`, can return any of them, so its subgraph isn't listed.
    fn returned_by_narrowed_fields(
        &self,
        state: &'graph SupergraphState,
    ) -> NarrowedFields<'graph> {
        let mut returned: NarrowedFields<'graph> = self
            .graph
            .node_weights()
            .filter_map(|node| match node {
                Node::SubgraphType(SubgraphType {
                    specialization: Some(SubgraphTypeSpecialization::Narrowed(data)),
                    ..
                }) => Some(((data.type_name, data.field_name), HashMap::new())),
                _ => None,
            })
            .collect();
        if returned.is_empty() {
            return returned;
        }
        for edge in self.graph.edge_references() {
            let Edge::FieldMove(field) = edge.weight() else {
                continue;
            };
            let head = &self.graph[edge.source()];
            let Some(per_subgraph) = returned.get_mut(&(head.name_str(), field.name)) else {
                continue;
            };
            let Some(subgraph) = head.subgraph_name() else {
                continue;
            };
            let mut types: Vec<&'graph str> = vec![];
            for edge in self.graph.edges(edge.target()) {
                let Edge::AbstractMove(name) = edge.weight() else {
                    continue;
                };
                match state.all_possible_types(name) {
                    Some(possible) => types.extend(possible.iter().map(String::as_str)),
                    None => types.push(name),
                }
            }
            if types.is_empty() {
                continue;
            }
            // a union field has a tail per member, the subgraph returns all of them
            per_subgraph
                .entry(subgraph.to_string())
                .or_default()
                .extend(types);
        }
        for per_subgraph in returned.values_mut() {
            for types in per_subgraph.values_mut() {
                types.sort_unstable();
                types.dedup();
            }
        }
        returned
    }

    pub fn pretty_print_node(&self, node_index: &NodeIndex) -> String {
        self.node(*node_index).unwrap().display_name()
    }

    pub fn pretty_print_edge(&self, edge_index: EdgeIndex, without_source: bool) -> String {
        let (source, target) = self.graph.edge_endpoints(edge_index).unwrap();
        let from = self.node(source).unwrap();
        let to = self.node(target).unwrap();
        let edge = self.edge(edge_index).unwrap();

        if without_source {
            format!("-({})- {}", edge, to)
        } else {
            format!("{} -({})- {}", from, edge, to)
        }
    }

    #[instrument(level = "trace", skip(self, state))]
    fn build_root_nodes(&mut self, state: &'graph SupergraphState) -> Result<(), GraphError> {
        self.query_root = self.upsert_node(Node::QueryRoot(state.query_type.as_str()));
        trace!("added root type for queries: {}", state.query_type);
        self.mutation_root = state.mutation_type.as_ref().map(|mutation_type| {
            trace!("added root type for mutations: {}", mutation_type);
            self.upsert_node(Node::MutationRoot(mutation_type.as_str()))
        });
        self.subscription_root = state.subscription_type.as_ref().map(|subscription_type| {
            trace!("added root type for subscriptions: {}", subscription_type);
            self.upsert_node(Node::SubscriptionRoot(subscription_type.as_str()))
        });

        Ok(())
    }

    pub fn upsert_node(&mut self, node: Node<'graph>) -> NodeIndex {
        match self.node_to_index.entry(node) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => {
                let index = self.graph.add_node(entry.key().clone());
                *entry.insert(index)
            }
        }
    }

    fn upsert_subgraph_node(
        &mut self,
        build_context: &mut GraphBuildContext<'graph>,
        state: &'graph SupergraphState,
        type_name: &'graph str,
        graph_id: &'graph str,
    ) -> Result<NodeIndex, GraphError> {
        let key = SubgraphNodeKey {
            type_name,
            graph_id,
        };
        if let Some(&node_index) = build_context.subgraph_nodes.get(&key) {
            return Ok(node_index);
        }

        let is_interface_object = state.is_interface_object_in_subgraph(type_name, graph_id);
        let subgraph = build_context.resolve_graph_id(state, graph_id)?.clone();
        let node_index = self.upsert_node(Node::new_node(type_name, subgraph, is_interface_object));
        build_context.subgraph_nodes.insert(key, node_index);
        Ok(node_index)
    }

    fn upsert_edge(&mut self, head: NodeIndex, tail: NodeIndex, edge: Edge<'graph>) -> EdgeIndex {
        let edges = self.upserted.entry((head, tail)).or_default();
        if let Some(&existing) = edges.iter().find(|&&index| self.graph[index] == edge) {
            return existing;
        }
        let index = self.graph.add_edge(head, tail, edge);
        edges.push(index);
        index
    }

    /// Add an edge without scanning the graph for an identical edge.
    /// Use only where the caller constructs each logical edge once.
    fn push_edge(&mut self, head: NodeIndex, tail: NodeIndex, edge: Edge<'graph>) -> EdgeIndex {
        self.graph.add_edge(head, tail, edge)
    }

    // __typename is a meta-field: it carries no declared field definition, so unlike
    // other fields it always resolves to a plain "String" move, regardless of parent type.
    fn push_typename_edge(
        &mut self,
        head: NodeIndex,
        tail: NodeIndex,
        parent_type_name: &'graph str,
    ) {
        self.push_edge(
            head,
            tail,
            Edge::create_field_move(
                "__typename",
                parent_type_name,
                true,
                0,
                None,
                None,
                vec![],
                None,
            ),
        );
    }

    #[instrument(level = "trace", skip(self, state, build_context, cached_rules))]
    fn build_entity_reference_edges(
        &mut self,
        state: &'graph SupergraphState,
        build_context: &mut GraphBuildContext<'graph>,
        cached_rules: &mut CachedFederationRules<'graph>,
    ) -> Result<(), GraphError> {
        // A mutation or subscription field runs where its root type is, and only once.
        // A @key on those root types can't be used to jump between subgraphs,
        // it would run the field again in another subgraph through `_entities`.
        let is_mutation_or_subscription = |name: &str| {
            state.mutation_type.as_deref() == Some(name)
                || state.subscription_type.as_deref() == Some(name)
        };
        for (def_name, definition) in state.definitions.iter().filter(|(name, definition)| {
            Self::can_have_entity_moves(definition) && !is_mutation_or_subscription(name)
        }) {
            let is_interface = definition.is_interface_type();
            let join_types = definition.join_types();

            let mut nodes = Vec::with_capacity(join_types.len());
            for join_type in join_types {
                nodes.push(self.upsert_subgraph_node(
                    build_context,
                    state,
                    def_name,
                    &join_type.graph_id,
                )?);
            }

            // Only resolvable join types with a @key can be jumped to.
            let mut keys = Vec::with_capacity(join_types.len());
            let mut targets = Vec::new();
            for (index, join_type) in join_types.iter().enumerate() {
                let key = match (join_type.resolvable, &join_type.key) {
                    (true, Some(key)) => {
                        targets.push(index);
                        let key_selection =
                            cached_rules.parse_key(state, &join_type.graph_id, def_name, key);
                        Some((key.as_str(), key_selection))
                    }
                    _ => None,
                };
                keys.push(key);
            }

            for (index1, join_type1) in join_types.iter().enumerate() {
                let head = nodes[index1];

                // Connects object and interface entities of the same name by @key
                for &index2 in &targets {
                    // In the same subgraph it's a self-move by join_type1's own key.
                    let (tail, key) = if join_type1.graph_id != join_types[index2].graph_id {
                        (nodes[index2], &keys[index2])
                    } else {
                        (head, &keys[index1])
                    };
                    let Some((key, key_selection)) = key else {
                        continue;
                    };

                    trace!(
                        "Creating entity move edge from '{}' to '{}' via key '{}'",
                        self.graph[head],
                        self.graph[tail],
                        key
                    );

                    self.upsert_edge(
                        head,
                        tail,
                        Edge::create_entity_move(key, key_selection.clone(), is_interface),
                    );
                }

                // Connects object types implementing @interfaceObject by @key
                if !join_type1.is_interface_object {
                    continue;
                }

                // only a resolvable @key can be jumped to, parsed above
                let Some((key, key_selection)) = &keys[index1] else {
                    continue;
                };

                let interface_object_name = def_name;
                let tail = head;

                let typename_selection = cached_rules.parse_key(
                    state,
                    &join_type1.graph_id,
                    interface_object_name,
                    "__typename",
                );

                for (object_type_name, object_type_definition) in state.definitions.iter() {
                    let SupergraphDefinition::Object(object_type) = object_type_definition else {
                        continue;
                    };

                    // Ignore if the object type does not implement the matching interface
                    if !object_type
                        .join_implements
                        .iter()
                        .any(|j| &j.interface == interface_object_name)
                    {
                        continue;
                    }

                    // In order to support fragments with type conditions
                    // or `__typename` on @interfaceObject
                    // we need tell the Query Planner that this action occured,
                    // so it knows to look for `__typename`,
                    // but using a resolable path.
                    // The subgraph defining the @interfaceObject has no idea,
                    // that it's an interface and what object types implement it.
                    // We need to collect `__typename` remotely (via entity call).
                    trace!(
                        "Creating @interfaceObject to type '{}' move edge from '{}/{}' to '{}/{}' via key '{}'",
                        object_type_name,
                        interface_object_name,
                        join_type1.graph_id,
                        interface_object_name,
                        join_type1.graph_id,
                        "__typename"
                    );
                    self.upsert_edge(
                        tail,
                        tail,
                        Edge::create_interface_object_type_move(
                            object_type_name,
                            typename_selection.clone(),
                        ),
                    );

                    // Connect them via @key of the @interfaceObject.
                    for join_type2 in object_type_definition.join_types() {
                        if join_type1.graph_id == join_type2.graph_id {
                            // it shouldn't really happen as the @interfaceObject is an object type,
                            // so no object types within the same subgraph can implement it,
                            // as it's not an interface.
                            continue;
                        }

                        let head = self.upsert_subgraph_node(
                            build_context,
                            state,
                            object_type_name,
                            &join_type2.graph_id,
                        )?;

                        trace!(
                            "Creating entity move edge from '{}/{}' to '{}/{}' via key '{}'",
                            interface_object_name,
                            join_type1.graph_id,
                            object_type_name,
                            join_type2.graph_id,
                            key
                        );

                        self.upsert_edge(
                            head,
                            tail,
                            Edge::create_entity_move(key, key_selection.clone(), is_interface),
                        );
                    }
                }
            }
        }

        Ok(())
    }

    #[instrument(level = "trace", skip(self, state, build_context))]
    fn build_interface_implementation_edges(
        &mut self,
        state: &'graph SupergraphState,
        build_context: &mut GraphBuildContext<'graph>,
    ) -> Result<(), GraphError> {
        for (def_name, definition) in state
            .definitions
            .iter()
            .filter(|(_, d)| matches!(d, SupergraphDefinition::Object(_)))
        {
            for join_implements in definition.join_implements() {
                let tail = self.upsert_subgraph_node(
                    build_context,
                    state,
                    def_name,
                    &join_implements.graph_id,
                )?;
                let head = self.upsert_subgraph_node(
                    build_context,
                    state,
                    &join_implements.interface,
                    &join_implements.graph_id,
                )?;

                trace!(
                    "Building interface implementation edge from '{}/{}' to '{}/{}'",
                    def_name,
                    join_implements.graph_id,
                    join_implements.interface,
                    join_implements.graph_id
                );

                self.upsert_edge(head, tail, Edge::AbstractMove(definition.name()));
            }
        }

        Ok(())
    }

    pub fn edges_to(&self, node_index: NodeIndex) -> impl Iterator<Item = EdgeReference<'_>> {
        self.graph
            .edges_directed(node_index, Direction::Incoming)
            .map(EdgeReference::from)
    }

    pub fn edges_from(&self, node_index: NodeIndex) -> impl Iterator<Item = EdgeReference<'_>> {
        self.graph
            .edges_directed(node_index, Direction::Outgoing)
            .map(EdgeReference::from)
    }

    #[instrument(level = "trace", skip(self, state, build_context))]
    fn link_root_edges(
        &mut self,
        state: &'graph SupergraphState,
        build_context: &mut GraphBuildContext<'graph>,
    ) -> Result<(), GraphError> {
        for (def_name, definition) in state
            .definitions
            .iter()
            .filter(|(_, definition)| Self::needs_output_traversal(definition))
        {
            if let Some(root_type) = definition.try_into_root_type() {
                // `subgraphs()` is sorted but may contain duplicate graph IDs if the SDL has
                // duplicate `@join__type`s. A root entrypoint is unique per root and graph.
                let mut graph_ids = definition.subgraphs();
                graph_ids.dedup();

                // Collect the root graphs that have at least one available field in one pass.
                // Root entrypoints only need to know whether each graph can resolve anything;
                // building a list of all available field names for every graph was unnecessary.
                let mut graphs_without_fields: HashSet<_> = graph_ids.iter().copied().collect();
                for field in definition.fields().values() {
                    if field.join_field.is_empty() {
                        // A field without join metadata is available in every graph containing
                        // its parent type.
                        graphs_without_fields.clear();
                        break;
                    }

                    for graph_id in field
                        .join_field
                        .iter()
                        .filter_map(|join_field| join_field.graph_id.as_deref())
                    {
                        graphs_without_fields.remove(graph_id);
                    }

                    if graphs_without_fields.is_empty() {
                        break;
                    }
                }

                for graph_id in graph_ids {
                    if !graphs_without_fields.contains(graph_id) {
                        let head = match root_type {
                            OperationKind::Query => Some(self.query_root),
                            OperationKind::Mutation => self.mutation_root,
                            OperationKind::Subscription => self.subscription_root,
                        }
                        .ok_or(GraphError::MissingRootType(root_type.clone()))?;

                        let subgraph = build_context.resolve_graph_id(state, graph_id)?.clone();
                        let tail =
                            self.upsert_node(Node::new_root_node(def_name, subgraph.clone()));

                        self.push_edge(
                            head,
                            tail,
                            Edge::SubgraphEntrypoint {
                                name: subgraph,
                                operation_kind: root_type.clone(),
                            },
                        );
                    }
                }
            }
        }

        Ok(())
    }

    /// The selection a context argument reads, parsed for each type declaring that context.
    fn context_selections(
        state: &'graph SupergraphState,
        graph_id: &str,
        context: &str,
        selection: &str,
    ) -> Arc<[TypeAwareSelection<'graph>]> {
        let mut selections: Vec<TypeAwareSelection> = state
            .contexts
            .get(context)
            .into_iter()
            .flatten()
            .map(|type_name| {
                FederationRules::parse_context_selection(state, graph_id, type_name, selection)
            })
            .collect();
        // ancestor paths can stay on an interface even when only its
        // implementations declare the context, so add an interface selection too
        for (interface, members) in &state.interface_to_object_types {
            // keep the direct selection if the interface already declares this context
            if selections
                .iter()
                .any(|selection| selection.type_name == *interface)
            {
                continue;
            }
            // keep each implementation behind its type condition so both field
            // fetching and context rewrites only apply to matching runtime objects
            let items = selections
                .iter()
                .filter(|selection| members.contains(selection.type_name))
                .map(|selection| {
                    SelectionItem::InlineFragment(InlineFragmentSelection {
                        type_condition: selection.type_name.to_string(),
                        selections: selection.selection_set.clone(),
                        skip_if: None,
                        include_if: None,
                        defer: None,
                    })
                })
                .collect::<Vec<_>>();
            if !items.is_empty() {
                selections.push(TypeAwareSelection {
                    type_name: interface,
                    selection_set: SelectionSet { items },
                });
            }
        }
        selections.into()
    }

    /// Returns the `@provides` of each field edge that has one, for `build_provides_edges`.
    #[instrument(level = "trace", skip(self, state, build_context, cached_rules))]
    fn build_field_edges(
        &mut self,
        state: &'graph SupergraphState,
        build_context: &mut GraphBuildContext<'graph>,
        cached_rules: &mut CachedFederationRules<'graph>,
    ) -> Result<HashMap<EdgeIndex, Provided>, GraphError> {
        let mut provides = HashMap::new();
        // Fields reading the same context selection in a subgraph share its parsed form.
        let mut context_selections: HashMap<(&str, &str, &str), Arc<[TypeAwareSelection]>> =
            HashMap::new();

        for (def_name, definition) in state
            .definitions
            .iter()
            .filter(|(_, definition)| Self::needs_output_traversal(definition))
        {
            // A type can repeat @join__type for one subgraph (one per @key), so visit each
            // subgraph once. Everything below adds each edge once per subgraph, no dedup needed.
            let mut subgraphs: BTreeMap<&str, bool> = BTreeMap::new();
            // The subgraphs an entity call can go into, with a key that's not `resolvable: false`
            let mut enterable: Vec<&str> = Vec::new();
            for join_type in definition.join_types() {
                *subgraphs.entry(join_type.graph_id.as_str()).or_default() |=
                    join_type.is_interface_object;
                if join_type.resolvable && join_type.key.is_some() {
                    enterable.push(join_type.graph_id.as_str());
                }
            }

            // The fields each subgraph has, sorted once per type. Asking every field's
            // @join__field list about every subgraph adds up on a type in hundreds of them.
            // A field without @join__field is in every subgraph that has the type.
            let mut everywhere = Vec::new();
            let mut fields_in: HashMap<&str, Vec<_>> = HashMap::new();
            for (index, (field_name, field_definition)) in definition.fields().iter().enumerate() {
                if field_definition.join_field.is_empty() {
                    everywhere.push((field_name, field_definition, None));
                    continue;
                }
                for join_field in &field_definition.join_field {
                    let Some(graph_id) = join_field.graph_id.as_deref() else {
                        continue;
                    };
                    let fields = fields_in.entry(graph_id).or_default();
                    // only the first @join__field for a subgraph counts
                    if fields.last().is_none_or(|&(last, _)| last != index) {
                        fields.push((index, (field_name, field_definition, Some(join_field))));
                    }
                }
            }

            for (graph_id, is_interface_object) in subgraphs {
                let subgraph_name = build_context.resolve_graph_id(state, graph_id)?.0.clone();
                let origin = state
                    .subgraph_origins
                    .get(&subgraph_name)
                    .unwrap_or(&subgraph_name);
                let has_resolvable_typename = matches!(
                    definition,
                    SupergraphDefinition::Object(_)
                        | SupergraphDefinition::Union(_)
                        | SupergraphDefinition::Interface(_)
                ) && !is_interface_object;

                if has_resolvable_typename {
                    trace!(
                        "[x] Creating owned field move edge '{}.__typename/{}' (type: String)",
                        def_name,
                        graph_id
                    );
                    let head =
                        self.upsert_subgraph_node(build_context, state, def_name, graph_id)?;
                    let tail =
                        self.upsert_subgraph_node(build_context, state, "String", graph_id)?;

                    self.push_typename_edge(head, tail, def_name);
                }

                trace!(
                    "[x] Creating self-referencing edge for '{}/{}'",
                    def_name,
                    graph_id
                );
                let head = self.upsert_subgraph_node(build_context, state, def_name, graph_id)?;
                self.push_edge(head, head, Edge::Selfie(def_name));

                let specific = fields_in.get(graph_id).into_iter().flatten();
                for &(field_name, field_definition, maybe_join_field) in
                    everywhere.iter().chain(specific.map(|(_, field)| field))
                {
                    let target_type = field_definition.field_type.inner_type();

                    // A field is considered "overridden" if its resolution is handled by a different subgraph.
                    // This prevents the current subgraph from creating a resolvable edge for a field it no longer owns.
                    // `Some` with the overriding subgraph's label, if it has one.
                    let taken_over = field_definition
                        .join_field
                        .iter()
                        .find(|jf| jf.override_value.as_ref() == Some(origin))
                        .map(|jf| jf.override_label.clone());

                    let is_external = maybe_join_field.is_some_and(|join_field| {
                        join_field.external && join_field.requires.is_none()
                    });

                    if is_external {
                        trace!(
                            "[ ] Field '{}.{}/{}' is external, skipping edge creation",
                            def_name,
                            field_name,
                            graph_id
                        );

                        continue;
                    }

                    // A `@requires` field is read with an entity call into this subgraph, there's
                    // none when it has no resolvable key for the type. Another subgraph may have
                    // the field, and an edge here would only end in a plan that can't be built.
                    let has_requires =
                        maybe_join_field.is_some_and(|join_field| join_field.requires.is_some());
                    if has_requires && !enterable.contains(&graph_id) {
                        trace!(
                            "[ ] Field '{}.{}/{}' has @requires but no entity call goes in, skipping",
                            def_name,
                            field_name,
                            graph_id
                        );
                        continue;
                    }

                    let requirements = maybe_join_field.and_then(|join_field| {
                        join_field.requires.as_ref().map(|requires_str| {
                            cached_rules.parse_requires(state, graph_id, def_name, requires_str)
                        })
                    });

                    let context_arguments = maybe_join_field
                        .map(|join_field| {
                            join_field
                                .context_arguments
                                .iter()
                                .map(|argument| ContextArgument {
                                    name: argument.name.clone(),
                                    type_in_graph: argument.type_in_graph.clone(),
                                    selections: context_selections
                                        .entry((graph_id, &argument.context, &argument.selection))
                                        .or_insert_with(|| {
                                            Self::context_selections(
                                                state,
                                                graph_id,
                                                &argument.context,
                                                &argument.selection,
                                            )
                                        })
                                        .clone(),
                                })
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();

                    // The type the field returns in this subgraph, when it's narrower than in the
                    // supergraph: `@join__field(graph: A, type: "[Book]")` on a field of an
                    // interface or a union. A scalar that's `ID!` here and `String!` there isn't
                    // narrowed, nothing is selected under it.
                    let narrowed_to = maybe_join_field
                        .and_then(|join_field| join_field.type_in_graph.as_ref())
                        .map(|type_in_graph| type_in_graph.inner_type())
                        .filter(|type_in_graph| *type_in_graph != target_type)
                        .filter(|_| {
                            matches!(
                                state.definitions.get(target_type),
                                Some(
                                    SupergraphDefinition::Interface(_)
                                        | SupergraphDefinition::Union(_)
                                )
                            )
                        });

                    // Parsed once, a union field has an edge per member. On a narrowed field it's
                    // written for the narrowed type, and read on it: read on the interface, a
                    // field of it would turn into a condition for each of its types, the ones
                    // this subgraph doesn't have there too.
                    let provided = maybe_join_field
                        .and_then(|join_field| {
                            cached_rules.parse_provides(
                                state,
                                join_field,
                                graph_id,
                                narrowed_to.unwrap_or(target_type),
                            )
                        })
                        .map(|selection_set| {
                            let provided = Provided::from_selection_set(&selection_set);
                            match narrowed_to {
                                Some(to) => provided.on_type(to),
                                None => provided,
                            }
                        });

                    // If a field points to a union type:
                    //
                    // ```
                    //
                    // type Viewer @join__type(graph: A) @join__type(graph: B) {
                    //   media: ViewerMedia
                    //   aMedia: ViewerMedia @join__field(graph: A)
                    //   bMedia: ViewerMedia @join__field(graph: B)
                    //   book: ViewerMedia @join__field(graph: A, type: "Book") @join__field(graph: B, type: "ViewerMedia")
                    //   song: ViewerMedia @join__field(graph: A)
                    // }
                    //
                    // union ViewerMedia
                    //   @join__type(graph: A)
                    //   @join__type(graph: B)
                    //   @join__unionMember(graph: A, member: "Book")
                    //   @join__unionMember(graph: B, member: "Book")
                    //   @join__unionMember(graph: A, member: "Song")
                    //   @join__unionMember(graph: B, member: "Movie") =
                    //   | Book
                    //   | Song
                    //   | Movie
                    //
                    // ```
                    //
                    // Viewer.media  (A,B)   = Book            (product of the intersection of A and B)
                    // Viewer.aMedia (A)     = Book | Song     (no intersection - it lives in a single subgraph)
                    // Viewer.bMedia (A)     = Book | Movie    (no intersection - it lives in a single subgraph)
                    // Viewer.book   (A,B)   = Book            (product of the intersection of A and B)
                    // Viewer.song   (A)     = Book | Sing     (no intersection - it lives in a single subgraph)
                    //
                    // We need to point it to a subset of object types.
                    // We do it by creating a new Node for each edge's tail,
                    // and from the tail we create abstract-move edges to the object types.
                    //
                    let target_type_is_union = matches!(
                        state.definitions.get(target_type),
                        Some(SupergraphDefinition::Union(_))
                    );
                    if target_type_is_union {
                        // Build union-member edges for the current subgraph only. Doing a global
                        // intersection here strips valid members from pinned paths such as
                        // Query.getResponse -> Response/A -> actions, where A knows the full union.
                        // A narrowed field has the one type it returns here.
                        let mut member_types: Vec<&str> = match narrowed_to {
                            Some(narrowed_to) => vec![narrowed_to],
                            None => state
                                .possible_types_in_subgraph(target_type, graph_id)
                                .into_iter()
                                .flatten()
                                .map(String::as_str)
                                .collect(),
                        };
                        member_types.sort_unstable();
                        let possible_members = Arc::new(member_types.clone());

                        trace!(
                            "Handling a field {}.{}/{} resolving a union type {}",
                            def_name,
                            field_name,
                            graph_id,
                            target_type
                        );

                        for member in member_types.iter().copied() {
                            let tail = self.upsert_node(Node::new_specialized_node(
                                target_type,
                                build_context.resolve_graph_id(state, graph_id)?.clone(),
                                state.is_interface_object_in_subgraph(target_type, graph_id),
                                SubgraphTypeSpecialization::UnionMembers(UnionMembersData {
                                    type_name: def_name,
                                    field_name,
                                    object_type_name: member,
                                    possible_members: Arc::clone(&possible_members),
                                }),
                            ));
                            let abstract_tail =
                                self.upsert_subgraph_node(build_context, state, member, graph_id)?;
                            // because we duplicate tails, we need to add __typename to all of them
                            let typename_tail = self.upsert_subgraph_node(
                                build_context,
                                state,
                                "String",
                                graph_id,
                            )?;

                            trace!(
                                "  [x] Creating field move edge '{}.__typename/{}' (type: String)",
                                def_name,
                                graph_id
                            );
                            self.push_typename_edge(tail, typename_tail, target_type);

                            trace!(
                                "  [x] Creating field move edge '{}.{}/{}' (type: String)",
                                def_name,
                                field_name,
                                graph_id
                            );
                            let edge = self.push_edge(
                                head,
                                tail,
                                Edge::create_field_move(
                                    field_name.as_str(),
                                    def_name.as_str(),
                                    Self::is_leaf_output_type(state, target_type),
                                    field_definition.field_type.list_depth(),
                                    maybe_join_field,
                                    requirements.clone(),
                                    context_arguments.clone(),
                                    taken_over.clone(),
                                ),
                            );
                            if let Some(provided) = &provided {
                                provides.insert(edge, provided.clone());
                            }

                            trace!(
                                "  [x] Creating abstract move edge for '{}.{}/{}' (union member: {})",
                                def_name, field_name, graph_id, member
                            );
                            self.push_edge(tail, abstract_tail, Edge::AbstractMove(member));
                            // a conditional `... on Union` keeps the fragment with a selfie, like
                            // any other type, and the path stays on this member's node. Not in a
                            // subgraph without the union, where the field is narrowed to a member:
                            // it can't take `... on Union` there, the condition goes on the member.
                            if state
                                .possible_types_in_subgraph(target_type, graph_id)
                                .is_some()
                            {
                                self.push_edge(tail, tail, Edge::Selfie(target_type));
                            }
                        }

                        continue;
                    }

                    trace!(
                        "[x] Creating field move edge '{}.{}/{}' (type: {})",
                        def_name,
                        field_name,
                        graph_id,
                        target_type
                    );

                    let is_interface_object =
                        state.is_interface_object_in_subgraph(target_type, graph_id);
                    // A field that returns an interface but another type in this subgraph,
                    // `@join__field(graph: A, type: "[Book]")`, leads to a node of its own: named
                    // after the interface, the type the operation has there, with its fields, and
                    // without the moves to the types A's schema has no fragment for there. Its
                    // edges are copied once the interface's are built, see `copy_narrowed_edges`.
                    let tail = match narrowed_to {
                        Some(to) => {
                            let tail = self.upsert_node(Node::new_specialized_node(
                                target_type,
                                build_context.resolve_graph_id(state, graph_id)?.clone(),
                                is_interface_object,
                                SubgraphTypeSpecialization::Narrowed(NarrowedFieldData {
                                    type_name: def_name,
                                    field_name,
                                    to,
                                }),
                            ));
                            let plain = self.upsert_subgraph_node(
                                build_context,
                                state,
                                target_type,
                                graph_id,
                            )?;
                            let to_node =
                                self.upsert_subgraph_node(build_context, state, to, graph_id)?;
                            build_context.narrowed.push(Narrowed {
                                tail,
                                plain,
                                to,
                                to_node,
                            });
                            tail
                        }
                        None => {
                            self.upsert_subgraph_node(build_context, state, target_type, graph_id)?
                        }
                    };

                    let edge = self.push_edge(
                        head,
                        tail,
                        Edge::create_field_move(
                            field_name.as_str(),
                            def_name.as_str(),
                            Self::is_leaf_output_type(state, target_type),
                            field_definition.field_type.list_depth(),
                            maybe_join_field,
                            requirements.clone(),
                            context_arguments,
                            taken_over.clone(),
                        ),
                    );
                    if let Some(provided) = provided {
                        provides.insert(edge, provided);
                    }

                    // If the target type is a root type, we handle it differently and checking if a re-entry is needed.
                    // Our goal is to find all "Query/subgraph" entrypoints
                    if let Some(root_entrypoints) = state
                        .maybe_root_type(target_type)
                        .and_then(|root_kind| get_entrypoints(self, &root_kind).ok())
                        .map(|edge_references| {
                            edge_references
                                .iter()
                                .map(|edge_ref| edge_ref.target())
                                .collect::<Vec<_>>()
                        })
                    {
                        for target_node_index in root_entrypoints {
                            let target_node = self.graph.node_weight(target_node_index).unwrap(); // safe because we know it's already there

                            let Some(subgraph) = target_node.subgraph_name() else {
                                continue;
                            };

                            if subgraph == subgraph_name {
                                continue;
                            }

                            trace!(
                                "[x] Creating root re-entry field move edge '{}.{}/{}' (type: {})",
                                def_name,
                                field_name,
                                graph_id,
                                target_node.display_name()
                            );

                            self.upsert_edge(
                                head,
                                target_node_index,
                                Edge::create_reentry_move(
                                    field_name.clone(),
                                    def_name.clone(),
                                    field_definition.field_type.list_depth(),
                                    maybe_join_field,
                                    taken_over.clone(),
                                ),
                            );
                        }
                    }
                }
            }
        }

        Ok(provides)
    }
}

impl<'graph> Graph<'graph> {
    /// A `@provides` field makes more fields available below it, but only on that path.
    ///
    /// The path gets its own copies of the nodes it goes through. A copy is keyed by its plain
    /// node and by what's provided on it, and it's built from just those two: the plain node's
    /// edges, pointed at the copies for what's provided further down. So:
    /// - it doesn't matter which `@provides` we get to first,
    /// - two paths that provide the same fields share their copies, different fields never do,
    /// - returning the same type isn't enough to keep what's provided. `User.related: User
    ///   @provides(fields: "name")` comes back to the copy it's on only because its own
    ///   `@provides` makes the same state again. Another `User` field without it goes to the
    ///   plain `User`.
    ///
    /// Runs after all other edges exist, because a copy only gets the edges its plain node has.
    #[instrument(level = "trace", skip(self, state))]
    fn build_provides_edges(
        &mut self,
        state: &'graph SupergraphState,
        provides: HashMap<EdgeIndex, Provided>,
    ) -> Result<(), GraphError> {
        // The map is in no particular order. Sorting keeps the node order, and so the plans,
        // the same between runs.
        let mut providing_edges: Vec<(String, EdgeIndex, String)> = provides
            .keys()
            .map(|&edge| {
                let (head, tail) = self.graph.edge_endpoints(edge).expect("edge exists");
                let Edge::FieldMove(field_move) = &self.graph[edge] else {
                    unreachable!("only field moves have @provides");
                };
                let graph_id = field_move
                    .join_field
                    .as_ref()
                    .and_then(|join_field| join_field.graph_id.clone())
                    .expect("@provides comes with a graph");
                let key = format!(
                    "{} {} {}",
                    self.graph[head], field_move.name, self.graph[tail]
                );
                (key, edge, graph_id)
            })
            .collect();
        providing_edges.sort_unstable();

        let mut ctx = ProvidesContext {
            state,
            provides,
            copies: HashMap::new(),
        };

        // Copies are built from the plain edges, so those stay as they are until every copy
        // exists.
        let mut redirects = Vec::new();
        for (_, edge, graph_id) in providing_edges {
            let target = self.graph.edge_endpoints(edge).expect("edge exists").1;
            let provided = ctx.provides[&edge].clone();
            let copy = self.provided_node(&mut ctx, target, provided, &graph_id)?;
            if copy != target {
                redirects.push((edge, copy));
            }
        }

        // `remove_edge` moves the last edge into the freed index. Going from the highest index
        // down, that's never one we still have to redirect.
        redirects.sort_unstable_by_key(|&(edge, _)| std::cmp::Reverse(edge));
        for (edge, copy) in redirects {
            let head = self.graph.edge_endpoints(edge).expect("edge exists").0;
            let weight = self.graph.remove_edge(edge).expect("edge exists");
            trace!(
                "Pointing provided field '{}.{}' at {}",
                self.graph[head].display_name(),
                weight.display_name(),
                self.graph[copy].display_name()
            );
            self.graph.add_edge(head, copy, weight);
        }

        Ok(())
    }

    /// The node for `original` with `provided` available on it: `original` itself when that
    /// adds nothing, its copy otherwise.
    fn provided_node(
        &mut self,
        ctx: &mut ProvidesContext<'graph>,
        original: NodeIndex,
        provided: Provided,
        graph_id: &str,
    ) -> Result<NodeIndex, GraphError> {
        let provided = self.prune_provided(ctx.state, original, provided, graph_id)?;
        if provided.is_empty() {
            return Ok(original);
        }
        if let Some(&copy) = ctx.copies.get(&(original, provided.clone())) {
            return Ok(copy);
        }

        let copy = self.upsert_node(self.graph[original].provides_copy(provided.to_string()));
        // Saved before the edges are, so a path that comes back to the same state ends up here.
        ctx.copies.insert((original, provided.clone()), copy);

        // `original` is a plain node, so these are plain edges, and `ctx.provides` knows them.
        let edges: Vec<(EdgeIndex, NodeIndex, Edge<'graph>)> = self
            .graph
            .edges(original)
            .map(|edge| (edge.id(), edge.target(), edge.weight().clone()))
            .collect();
        for (edge_index, target, edge) in edges {
            let target = match &edge {
                Edge::FieldMove(field_move) => {
                    let mut below = provided
                        .fields
                        .get(field_move.name)
                        .cloned()
                        .unwrap_or_default();
                    // A field narrowed in this subgraph is read with the type it has here, so
                    // what's provided under it is for that type, like its own `@provides`.
                    if let Some(to) = self.graph[target].narrowed_field_type() {
                        below = below.on_type(to);
                    }
                    // The field's own `@provides` counts on every path.
                    if let Some(own) = ctx.provides.get(&edge_index) {
                        below.merge(own.clone());
                    }
                    self.provided_node(ctx, target, below, graph_id)?
                }
                Edge::AbstractMove(type_name) => {
                    let below = provided
                        .on_types
                        .get(*type_name)
                        .cloned()
                        .unwrap_or_default();
                    self.provided_node(ctx, target, below, graph_id)?
                }
                // `... on Order` on an `Order` keeps the provided fields.
                Edge::Selfie(_) if target == original => copy,
                // Provided fields are gone after an entity call, even to the same subgraph.
                _ => target,
            };
            self.graph.add_edge(copy, target, edge);
        }

        // What's left are `@external` fields and type conditions, only available on this path.
        let type_name = self.graph[original].name_str();
        let parent_type_name = ctx
            .state
            .definitions
            .get(type_name)
            .ok_or_else(|| GraphError::DefinitionNotFound(type_name.to_string()))?
            .name();
        let subgraph = ctx.state.resolve_graph_id(graph_id)?;
        for (field_name, below) in &provided.fields {
            if self.field_targets(original, field_name).next().is_some() {
                continue;
            }
            let field_definition = field_definition(ctx.state, type_name, field_name)?;
            let return_type_name = field_definition.field_type.inner_type();
            let plain = self.upsert_node(Node::new_node(
                return_type_name,
                subgraph.clone(),
                ctx.state
                    .is_interface_object_in_subgraph(return_type_name, graph_id),
            ));
            let target = self.provided_node(ctx, plain, below.clone(), graph_id)?;
            self.graph.add_edge(
                copy,
                target,
                Edge::create_field_move(
                    field_definition.name.as_str(),
                    parent_type_name,
                    ctx.state.is_scalar_type(return_type_name),
                    field_definition.field_type.list_depth(),
                    None,
                    None,
                    vec![],
                    None,
                ),
            );
        }
        for (on_type, below) in &provided.on_types {
            if self.member_targets(original, on_type).next().is_some() {
                continue;
            }
            let on_type_name = ctx
                .state
                .definitions
                .get(on_type)
                .ok_or_else(|| GraphError::DefinitionNotFound(on_type.clone()))?
                .name();
            let plain = self.upsert_node(Node::new_node(
                on_type_name,
                subgraph.clone(),
                ctx.state.is_interface_object_in_subgraph(on_type, graph_id),
            ));
            let target = self.provided_node(ctx, plain, below.clone(), graph_id)?;
            self.graph
                .add_edge(copy, target, Edge::AbstractMove(on_type_name));
        }

        Ok(copy)
    }

    /// Drops the parts of `provided` that `node` has anyway, and folds `... on T` into the
    /// fields when `node` is a `T`. What's left is the key of the copy.
    fn prune_provided(
        &self,
        state: &SupergraphState,
        node: NodeIndex,
        mut provided: Provided,
        graph_id: &str,
    ) -> Result<Provided, GraphError> {
        // Most edges of a copy have nothing provided below them.
        if provided.is_empty() {
            return Ok(provided);
        }
        let type_name = self.graph[node].name_str();
        while let Some(same_type) = provided.on_types.remove(type_name) {
            provided.merge(same_type);
        }

        let mut pruned = Provided::default();
        for (field_name, below) in provided.fields {
            let targets: Vec<NodeIndex> = self.field_targets(node, &field_name).collect();
            if targets.is_empty() {
                // `@external`, the path is the only way to get it.
                let plain = match below.is_empty() {
                    true => None,
                    false => self.plain_node_of_field(state, node, &field_name, graph_id)?,
                };
                let below = match plain {
                    Some(plain) => self.prune_provided(state, plain, below, graph_id)?,
                    None => below,
                };
                pruned.fields.insert(field_name, below);
                continue;
            }
            // The subgraph resolves it anyway, so only what's below can add something.
            let mut kept = Provided::default();
            for target in targets {
                kept.merge(self.prune_provided(state, target, below.clone(), graph_id)?);
            }
            if !kept.is_empty() {
                pruned.fields.insert(field_name, kept);
            }
        }

        for (on_type, below) in provided.on_types {
            let members: Vec<NodeIndex> = self.member_targets(node, &on_type).collect();
            if members.is_empty() {
                // On a union member tail, it's another member's condition.
                if self.graph[node].union_members_data().is_some() {
                    continue;
                }
                // An `@external` abstract field has no member edges here, the path adds one.
                let plain = Node::new_node(
                    &on_type,
                    state.resolve_graph_id(graph_id)?,
                    state.is_interface_object_in_subgraph(&on_type, graph_id),
                );
                let below = match self.node_to_index.get(&plain) {
                    Some(&plain) => self.prune_provided(state, plain, below, graph_id)?,
                    None => below,
                };
                pruned.on_types.insert(on_type, below);
                continue;
            }
            let mut kept = Provided::default();
            for member in members {
                kept.merge(self.prune_provided(state, member, below.clone(), graph_id)?);
            }
            if !kept.is_empty() {
                pruned.on_types.insert(on_type, kept);
            }
        }

        Ok(pruned)
    }

    fn field_targets<'a>(
        &'a self,
        node: NodeIndex,
        field_name: &'a str,
    ) -> impl Iterator<Item = NodeIndex> + 'a {
        self.graph
            .edges(node)
            .filter(move |edge| matches!(edge.weight(), Edge::FieldMove(field_move) if field_move.name == field_name))
            .map(|edge| edge.target())
    }

    fn member_targets<'a>(
        &'a self,
        node: NodeIndex,
        type_name: &'a str,
    ) -> impl Iterator<Item = NodeIndex> + 'a {
        self.graph
            .edges(node)
            .filter(
                move |edge| matches!(edge.weight(), Edge::AbstractMove(name) if *name == type_name),
            )
            .map(|edge| edge.target())
    }

    /// The plain node an `@external` field would lead to, if it's in the graph already.
    fn plain_node_of_field(
        &self,
        state: &SupergraphState,
        node: NodeIndex,
        field_name: &str,
        graph_id: &str,
    ) -> Result<Option<NodeIndex>, GraphError> {
        let field_definition = field_definition(state, self.graph[node].name_str(), field_name)?;
        let return_type_name = field_definition.field_type.inner_type();
        let plain = Node::new_node(
            return_type_name,
            state.resolve_graph_id(graph_id)?,
            state.is_interface_object_in_subgraph(return_type_name, graph_id),
        );
        Ok(self.node_to_index.get(&plain).copied())
    }
}

fn field_definition<'a>(
    state: &'a SupergraphState,
    type_name: &str,
    field_name: &str,
) -> Result<&'a SupergraphField, GraphError> {
    state
        .definitions
        .get(type_name)
        .ok_or_else(|| GraphError::DefinitionNotFound(type_name.to_string()))?
        .fields()
        .get(field_name)
        .ok_or_else(|| {
            GraphError::FieldDefinitionNotFound(field_name.to_string(), type_name.to_string())
        })
}

struct ProvidesContext<'a> {
    state: &'a SupergraphState,
    /// The own `@provides` of each plain field edge that has one.
    provides: HashMap<EdgeIndex, Provided>,
    /// Copies, by their plain node and what's provided on them.
    copies: HashMap<(NodeIndex, Provided), NodeIndex>,
}

/// Print me with `println!("{}", graph);` to see the graph in DOT/digraph format.
impl Display for Graph<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", Dot::with_config(&self.graph, &[]))
    }
}

/// The field moves out of each node, sorted by the field name's hash, then its entity moves, all
/// in one list. The walker looks a field up on every path, and a type can have hundreds of fields
/// to go through otherwise. One list instead of a map of lists keeps building the graph cheap.
#[derive(Debug, Default)]
struct EdgeIndexes {
    /// Per node, where its field moves and where its entity moves start in `edges`, and one more
    /// entry for the end.
    starts: Vec<(u32, u32)>,
    /// The field name's hash and the edge. Entity moves have no name, theirs is `NO_NAME`, and
    /// only `fields` looks at the hash.
    edges: Vec<(u64, EdgeIndex)>,
}

const NO_NAME: u64 = 0;

impl EdgeIndexes {
    fn fields(&self, node: NodeIndex) -> &[(u64, EdgeIndex)] {
        match self.starts.get(node.index()) {
            Some(&(fields, entities)) => &self.edges[fields as usize..entities as usize],
            None => &[],
        }
    }

    fn entity_moves(&self, node: NodeIndex) -> impl Iterator<Item = EdgeIndex> + '_ {
        let moves = match (
            self.starts.get(node.index()),
            self.starts.get(node.index() + 1),
        ) {
            (Some(&(_, entities)), Some(&(next, _))) => {
                &self.edges[entities as usize..next as usize]
            }
            _ => &[],
        };
        moves.iter().map(|(_, index)| *index)
    }
}

fn name_hash(name: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = rustc_hash::FxHasher::default();
    name.hash(&mut hasher);
    hasher.finish()
}

/// Object types every subgraph treats the same way, in groups. The same keys and the same
/// subgraphs, the same interfaces and unions in each, the same fields with the same
/// `@join__field` in each: everything the graph is built from but the name. A type that names
/// itself, like `next: Movie`, has nothing in common with another one. The planner plans the same
/// selections on two of them once, see the walker.
fn interchangeable_types(
    state: &SupergraphState,
) -> (HashMap<&str, u32>, HashMap<&str, TypeProfile<'_>>) {
    // Fragments on two object types only sit side by side under a field of an interface or a
    // union both are in, so only those types are ever compared. Most types of a big schema
    // aren't in one, and a schema with none has nothing to work out.
    let in_abstract_types: HashSet<&str> = state
        .definitions
        .iter()
        .filter(|(_, definition)| {
            matches!(
                definition,
                SupergraphDefinition::Interface(_) | SupergraphDefinition::Union(_)
            )
        })
        .filter_map(|(name, _)| state.all_possible_types(name))
        .flatten()
        .map(String::as_str)
        .collect();
    if in_abstract_types.len() < 2 {
        return Default::default();
    }
    // a type named in a field set, like `@provides(fields: "... on Book { title }")`, gets
    // something the others don't
    let Some(named_in_field_sets) = types_named_in_field_sets(state) else {
        return Default::default();
    };
    let mut unions: HashMap<&str, Vec<(&str, &str)>> = HashMap::new();
    for (name, definition) in state.definitions.iter() {
        if let SupergraphDefinition::Union(union_type) = definition {
            for member in &union_type.union_members {
                unions
                    .entry(member.member.as_str())
                    .or_default()
                    .push((name.as_str(), member.graph.as_str()));
            }
        }
    }
    for memberships in unions.values_mut() {
        memberships.sort_unstable();
    }
    let mut profiles = HashMap::new();
    let mut seen = ProfileParts::default();
    // equal signatures hash the same, so only the ones in a bucket get compared
    let mut buckets: HashMap<u64, Vec<(TypeSignature, Vec<&str>)>> = HashMap::new();
    for (name, definition) in state.definitions.iter() {
        let SupergraphDefinition::Object(object) = definition else {
            continue;
        };
        if !in_abstract_types.contains(name.as_str()) {
            continue;
        }
        // an interface object in some subgraph turns into these types with its own moves, and
        // an interface with a key is called as the interface, with a type rewritten per type
        let behind_interface_object = object.join_implements.iter().any(|join| {
            matches!(
                state.definitions.get(&join.interface),
                Some(SupergraphDefinition::Interface(interface))
                    if interface.join_type.iter().any(|join| join.is_interface_object || join.key.is_some())
            )
        });
        if object.root_type.is_some()
            || behind_interface_object
            || named_in_field_sets.contains(name.as_str())
        {
            continue;
        }
        let unions = unions.get(name.as_str()).map_or(&[][..], Vec::as_slice);
        let signature = TypeSignature::of(object, unions);

        if let Some(profile) = type_profile(state, name, object, unions, &signature, &mut seen) {
            profiles.insert(name.as_str(), profile);
        }

        // a type that names itself can't be swapped for another
        if signature.fields.iter().any(|field| field.names_type(name)) {
            continue;
        }
        let bucket = buckets.entry(signature.bucket()).or_default();
        match bucket.iter_mut().find(|(other, _)| *other == signature) {
            Some((_, names)) => names.push(name.as_str()),
            None => bucket.push((signature, vec![name.as_str()])),
        }
    }
    let mut signatures: Vec<Vec<&str>> = buckets
        .into_values()
        .flatten()
        .map(|(_, names)| names)
        .filter(|names| names.len() > 1)
        .collect();
    signatures.sort();
    let mut groups = HashMap::new();
    for (group, names) in signatures.into_iter().enumerate() {
        for name in names {
            groups.insert(name, group as u32);
        }
    }
    (groups, profiles)
}

/// What `interchangeable_for` compares of `object`. `None` when it has no single key made of
/// plain fields.
fn type_profile<'a>(
    state: &SupergraphState,
    name: &str,
    object: &'a SupergraphObjectType,
    unions: &[(&'a str, &'a str)],
    signature: &TypeSignature<'a>,
    seen: &mut ProfileParts<'a>,
) -> Option<TypeProfile<'a>> {
    // A path between two subgraphs takes the key, so it's the same for both types only when the
    // key is: the same plain fields everywhere, which `interchangeable_for` compares like any
    // other field. A key like `details { code }` reads fields of another type, and those can
    // come from other places per type, through an `@override` or a `@provides` on one of them,
    // so the planner would send one type's objects the way the other's go.
    // A plain key is field names and nothing else, no selections, arguments, aliases or
    // directives. The same one in every subgraph, written in any order.
    let mut key = None;
    for join in &object.join_type {
        let parsed = seen
            .keys
            .entry(join.key.as_deref()?)
            .or_insert_with_key(|key| {
                let mut names = plain_field_names(key)?;
                names.sort_unstable();
                Some(names.into())
            })
            .clone()?;
        match &key {
            None => key = Some(parsed),
            Some(first) if *first == parsed => {}
            Some(_) => return None,
        }
    }
    let key = key?;
    if key.is_empty() || !key.iter().all(|name| object.fields.contains_key(name)) {
        return None;
    }
    let subgraphs = object
        .join_type
        .iter()
        .map(|join| {
            let mut memberships: Vec<&str> = object
                .join_implements
                .iter()
                .filter(|implements| implements.graph_id == join.graph_id)
                .map(|implements| implements.interface.as_str())
                .chain(
                    unions
                        .iter()
                        .filter(|(_, graph)| *graph == join.graph_id)
                        .map(|(union, _)| *union),
                )
                .collect();
            memberships.sort_unstable();
            let next = seen.memberships.len() as u32;
            (
                join.graph_id.as_str(),
                SubgraphProfile {
                    memberships: *seen.memberships.entry(memberships).or_insert(next),
                    // with `resolvable: false` the objects can come from there, but no entity
                    // call goes in
                    resolvable: join.resolvable,
                },
            )
        })
        .collect();
    let fields = signature
        .fields
        .iter()
        .filter(|field| !field.names_type(name))
        .map(|field| {
            let mut field = field.clone();
            // in every subgraph that has the type, so in the one the objects are in, and a path
            // there beats any other: which subgraphs those are doesn't matter. Only for a leaf:
            // under a field with selections a path through another subgraph can win for a field
            // below, and that subgraph has to have both types.
            if field.join_fields.is_empty()
                && Graph::is_leaf_output_type(state, field.field_type.inner_type())
            {
                field.resolvable_in = None;
            }
            (field.name, seen.fields.id(field))
        })
        .collect();
    Some(TypeProfile {
        key,
        subgraphs,
        fields,
    })
}

/// See `Graph::narrowed_fields`.
pub(crate) type NarrowedFields<'graph> =
    HashMap<(&'graph str, &'graph str), HashMap<String, Vec<&'graph str>>>;

/// See `Graph::required_fields`.
pub(crate) type RequiredFields<'graph> =
    HashMap<&'graph str, HashMap<&'graph str, Option<Vec<String>>>>;

fn required_fields(state: &SupergraphState) -> RequiredFields<'_> {
    let mut required = RequiredFields::new();
    // the same `@requires` on many types gets parsed once
    let mut parsed: HashMap<&str, Option<Vec<String>>> = HashMap::new();
    for (type_name, definition) in state.definitions.iter() {
        for (field_name, field) in definition.fields() {
            let mut all_requires = field
                .join_field
                .iter()
                .filter_map(|join| join.requires.as_deref())
                .peekable();
            if all_requires.peek().is_none() {
                continue;
            }
            let mut fields = Some(Vec::new());
            for requires in all_requires {
                let plain = parsed
                    .entry(requires)
                    .or_insert_with(|| plain_field_names(requires));
                fields = match (fields, plain) {
                    (Some(mut fields), Some(plain)) => {
                        for name in plain.iter() {
                            if !fields.contains(name) {
                                fields.push(name.clone());
                            }
                        }
                        Some(fields)
                    }
                    _ => None,
                };
            }
            required
                .entry(type_name.as_str())
                .or_default()
                .insert(field_name.as_str(), fields);
        }
    }
    required
}

/// The field names in `fields`, when it's only fields without arguments or selections, like
/// `"price currency"`.
fn plain_field_names(fields: &str) -> Option<Vec<String>> {
    FederationRules::parse_field_set(fields)?
        .items
        .into_iter()
        .map(|selection| match selection {
            QuerySelection::Field(field)
                if field.alias.is_none()
                    && field.arguments.is_empty()
                    && field.directives.is_empty()
                    && field.selection_set.items.is_empty() =>
            {
                Some(field.name)
            }
            _ => None,
        })
        .collect()
}

/// The types the `@key`, `@provides`, `@requires` and `@fromContext` field sets name, in a
/// `... on T`. `None` when one doesn't parse, as then there's no telling.
fn types_named_in_field_sets(state: &SupergraphState) -> Option<HashSet<&str>> {
    // most are the same few, like `"id"`, so each gets parsed once
    let mut field_sets = HashSet::new();
    for definition in state.definitions.values() {
        let join_types = match definition {
            SupergraphDefinition::Object(object) => object.join_type.as_slice(),
            SupergraphDefinition::Interface(interface) => interface.join_type.as_slice(),
            _ => &[],
        };
        field_sets.extend(join_types.iter().filter_map(|join| join.key.as_deref()));
        for field in definition.fields().values() {
            for join in &field.join_field {
                field_sets.extend(
                    [&join.provides, &join.requires]
                        .into_iter()
                        .flatten()
                        .map(String::as_str),
                );
                for argument in &join.context_arguments {
                    let selection = argument.selection.trim();
                    field_sets.insert(
                        selection
                            .strip_prefix('{')
                            .and_then(|inner| inner.strip_suffix('}'))
                            .unwrap_or(selection),
                    );
                }
            }
        }
    }
    let mut named = HashSet::new();
    for fields in field_sets {
        collect_type_conditions(
            &FederationRules::parse_field_set(fields)?,
            &mut named,
            state,
        );
    }
    Some(named)
}

fn collect_type_conditions<'s>(
    selection_set: &QuerySelectionSet<'_, String>,
    named: &mut HashSet<&'s str>,
    state: &'s SupergraphState,
) {
    for selection in &selection_set.items {
        match selection {
            QuerySelection::Field(field) => {
                collect_type_conditions(&field.selection_set, named, state)
            }
            QuerySelection::InlineFragment(fragment) => {
                if let Some(QueryTypeCondition::On(type_name)) = &fragment.type_condition {
                    if let Some((name, _)) = state.definitions.get_key_value(type_name) {
                        named.insert(name.as_str());
                    }
                }
                collect_type_conditions(&fragment.selection_set, named, state)
            }
            QuerySelection::FragmentSpread(_) => {}
        }
    }
}

/// Everything about an object type the graph is built from, but its name, see
/// `interchangeable_types`. Lists that come in no particular order are sorted.
#[derive(PartialEq)]
struct TypeSignature<'a> {
    join_type: Vec<&'a JoinTypeDirective>,
    join_implements: Vec<&'a JoinImplementsDirective>,
    unions: Vec<(&'a str, &'a str)>,
    subgraphs: Vec<&'a str>,
    requires_scopes: &'a [RequiresScopesDirective],
    policy: &'a [PolicyDirective],
    authenticated: &'a [AuthenticatedDirective],
    cost: Option<&'a CostDirective>,
    /// By name.
    fields: Vec<FieldProfile<'a>>,
}

impl<'a> TypeSignature<'a> {
    fn of(object: &'a SupergraphObjectType, unions: &[(&'a str, &'a str)]) -> Self {
        let mut join_type: Vec<_> = object.join_type.iter().collect();
        join_type.sort_by(|a, b| {
            (
                &a.graph_id,
                &a.key,
                a.extension,
                a.resolvable,
                a.is_interface_object,
            )
                .cmp(&(
                    &b.graph_id,
                    &b.key,
                    b.extension,
                    b.resolvable,
                    b.is_interface_object,
                ))
        });
        let mut join_implements: Vec<_> = object.join_implements.iter().collect();
        join_implements
            .sort_by(|a, b| (&a.graph_id, &a.interface).cmp(&(&b.graph_id, &b.interface)));
        let mut subgraphs: Vec<_> = object
            .used_in_subgraphs
            .iter()
            .map(String::as_str)
            .collect();
        subgraphs.sort_unstable();
        let mut fields: Vec<_> = object.fields.values().map(FieldProfile::of).collect();
        fields.sort_by(|a, b| a.name.cmp(b.name));
        TypeSignature {
            join_type,
            join_implements,
            unions: unions.to_vec(),
            subgraphs,
            requires_scopes: &object.requires_scopes,
            policy: &object.policy,
            authenticated: &object.authenticated,
            cost: object.cost.as_ref(),
            fields,
        }
    }

    /// A hash of the parts that hash. Equal signatures have equal ones.
    fn bucket(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = rustc_hash::FxHasher::default();
        for join in &self.join_type {
            (&join.graph_id, &join.key).hash(&mut hasher);
        }
        self.subgraphs.hash(&mut hasher);
        for field in &self.fields {
            field.bucket().hash(&mut hasher);
        }
        hasher.finish()
    }
}

/// Everything about a field the graph is built from, see `interchangeable_types`.
#[derive(Clone, PartialEq)]
struct FieldProfile<'a> {
    name: &'a str,
    field_type: &'a TypeNode,
    inaccessible: bool,
    /// By subgraph. Two for one subgraph keep the schema's order, which can only make two
    /// fields look different.
    join_fields: Vec<&'a JoinFieldDirective>,
    /// By name.
    arguments: Vec<(&'a str, &'a TypeNode)>,
    requires_scopes: &'a [RequiresScopesDirective],
    policy: &'a [PolicyDirective],
    authenticated: &'a [AuthenticatedDirective],
    cost: Option<&'a CostDirective>,
    list_size: Option<&'a ListSizeDirective>,
    /// `None` when it doesn't matter, see `interchangeable_types`.
    resolvable_in: Option<&'a [u16]>,
}

impl<'a> FieldProfile<'a> {
    fn of(field: &'a SupergraphField) -> Self {
        let mut join_fields: Vec<_> = field.join_field.iter().collect();
        join_fields.sort_by(|a, b| a.graph_id.cmp(&b.graph_id));
        let mut arguments: Vec<_> = field
            .argument_types
            .iter()
            .map(|(name, type_node)| (name.as_str(), type_node))
            .collect();
        arguments.sort_by(|a, b| a.0.cmp(b.0));
        FieldProfile {
            name: &field.name,
            field_type: &field.field_type,
            inaccessible: field.inaccessible,
            join_fields,
            arguments,
            requires_scopes: &field.requires_scopes,
            policy: &field.policy,
            authenticated: &field.authenticated,
            cost: field.cost.as_ref(),
            list_size: field.list_size.as_ref(),
            resolvable_in: Some(&field.resolvable_in),
        }
    }

    /// A hash of the parts that hash. Equal profiles have equal ones.
    fn bucket(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = rustc_hash::FxHasher::default();
        (self.name, self.field_type, self.resolvable_in).hash(&mut hasher);
        hasher.finish()
    }

    /// Whether it returns `type_name`, or takes or reads it somewhere.
    fn names_type(&self, type_name: &str) -> bool {
        self.field_type.inner_type() == type_name
            || self
                .arguments
                .iter()
                .any(|(_, argument)| argument.inner_type() == type_name)
            || self.join_fields.iter().any(|join| {
                join.type_in_graph
                    .as_ref()
                    .is_some_and(|type_node| type_node.inner_type() == type_name)
                    || join
                        .context_arguments
                        .iter()
                        .any(|argument| argument.type_in_graph.inner_type() == type_name)
            })
    }
}

/// What decides how the planner plans the fields of an object type, field by field, for types
/// that aren't the same everywhere, see `Graph::interchangeable_for`.
#[derive(Debug)]
pub(crate) struct TypeProfile<'graph> {
    /// The fields of its key, sorted, the same plain fields in every subgraph that has it, like
    /// `id` or `id sku`. A path between two subgraphs then never needs a third one.
    key: Arc<[String]>,
    /// The subgraphs that have it, with what decides how the planner goes in and out there.
    subgraphs: HashMap<&'graph str, SubgraphProfile>,
    /// Each field that doesn't name the type, with the id of its `FieldProfile`.
    fields: HashMap<&'graph str, u32>,
}

/// An object type in one subgraph, see `TypeProfile::subgraphs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SubgraphProfile {
    /// The interfaces and unions it's in there, the same id for the same ones.
    memberships: u32,
    /// Whether an entity call can go in, so not `resolvable: false`.
    resolvable: bool,
}

/// What the type profiles share, worked out once for all of them, see `type_profile`.
#[derive(Default)]
struct ProfileParts<'a> {
    /// The planner compares these a lot, so each distinct one gets an id.
    fields: FieldProfileIds<'a>,
    /// The same interfaces and unions get the same id.
    memberships: HashMap<Vec<&'a str>, u32>,
    /// Most types have the same few keys, like `id`, so each gets parsed once.
    keys: HashMap<&'a str, Option<Arc<[String]>>>,
}

/// Gives each distinct `FieldProfile` an id, see `TypeProfile::fields`.
#[derive(Default)]
struct FieldProfileIds<'a> {
    /// Equal profiles hash the same, so only the ones in a bucket get compared.
    buckets: HashMap<u64, Vec<(FieldProfile<'a>, u32)>>,
    count: u32,
}

impl<'a> FieldProfileIds<'a> {
    fn id(&mut self, profile: FieldProfile<'a>) -> u32 {
        let bucket = self.buckets.entry(profile.bucket()).or_default();
        if let Some((_, id)) = bucket.iter().find(|(other, _)| *other == profile) {
            return *id;
        }
        let id = self.count;
        self.count += 1;
        bucket.push((profile, id));
        id
    }
}
