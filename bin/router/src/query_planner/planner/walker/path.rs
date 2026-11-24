use crate::query_planner::ast::defer::DeferId;
use std::rc::Rc;
use std::{cmp, fmt::Debug};

use petgraph::graph::{EdgeIndex, NodeIndex};

use crate::query_planner::ast::merge_path::Condition;
use crate::query_planner::graph::node::UnionMembersData;
use crate::query_planner::planner::walker::pathfinder::NavigationTarget;
use crate::query_planner::{
    ast::arguments::ArgumentsMap,
    graph::{
        edge::{Edge, EdgeReference, NON_FIELD_MOVE_COST},
        Graph,
    },
    planner::tree::query_tree_node::QueryTreeNode,
};

/// This structure contains attributes from the original selection set that was part of the incoming operation.
#[derive(Debug, Clone, Default)]
pub struct SelectionAttributes {
    pub alias: Option<String>,
    pub arguments: Option<ArgumentsMap>,
    /// On a type condition planned for several object types, all of them, sorted: types the
    /// planner can't tell apart, with the same selections, see `Graph::interchangeable`. None
    /// of them is first, what's planned is planned for each.
    pub types: Option<Rc<[String]>>,
}

impl PartialEq for SelectionAttributes {
    fn eq(&self, other: &Self) -> bool {
        self.alias == other.alias && self.arguments == other.arguments && self.types == other.types
    }
}

// So comparing two `Rc`s of it checks whether they're the same allocation first. Paths into a
// field share one, so that's usually all it takes.
impl Eq for SelectionAttributes {}

#[derive(Debug, Clone)]
pub struct ContextRequirement {
    pub argument: usize,
    pub selection: usize,
    pub levels: usize,
    pub segments_back: usize,
    pub cost: u64,
    pub tree: Rc<QueryTreeNode>,
}

#[derive(Debug, Clone)]
pub struct PathSegment {
    // Link to the previous step, null for the first segment originating from rootNode
    prev: Option<Rc<PathSegment>>,
    /// How many segments the path has up to and including this one.
    /// Lets the getters below allocate once, with the right size.
    depth: u32,
    pub edge_index: EdgeIndex,
    tail_node: NodeIndex,
    cumulative_cost: u64,
    pub requirement_tree: Option<Rc<QueryTreeNode>>,
    // `None` when empty, and cloning it is a refcount bump
    context_requirements: Option<Rc<[Rc<ContextRequirement>]>>,
    /// Shared by every path into the same field, built once with its navigation target
    pub selection_attributes: Option<Rc<SelectionAttributes>>,
    pub condition: Option<Condition>,
    /// Set where the path enters a deferred fragment.
    pub defer: Option<DeferId>,
}

impl PathSegment {
    /// The node this segment's edge leads to.
    pub fn tail_node(&self) -> NodeIndex {
        self.tail_node
    }

    pub fn context_requirements(&self) -> &[Rc<ContextRequirement>] {
        self.context_requirements.as_deref().unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PossibleUnionMembers<'graph> {
    All(&'graph [&'graph str]),
    One(&'graph str),
}

impl<'graph> PossibleUnionMembers<'graph> {
    fn contains(&self, member_type_name: &str) -> bool {
        match self {
            Self::All(members) => members.contains(&member_type_name),
            Self::One(member) => *member == member_type_name,
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::All(members) => members.len(),
            Self::One(_) => 1,
        }
    }

    fn as_vec(&self) -> Vec<&'graph str> {
        match self {
            Self::All(members) => members.to_vec(),
            Self::One(member) => vec![member],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnionContext<'graph> {
    data: &'graph UnionMembersData<'graph>,
    pub subgraph: &'graph str,
    pub member_name: &'graph str,
    possible_members: PossibleUnionMembers<'graph>,
    /// The members every subgraph a path could take for this field returns, once
    /// `narrow_partial_union_paths` worked them out. The others aren't there, so no fragment is
    /// planned for them with another's, see `reachable_types`.
    shared_members: Option<Rc<[&'graph str]>>,
}

impl<'graph> UnionContext<'graph> {
    pub(crate) fn can_resolve_member(&self, member_type_name: &str) -> bool {
        self.possible_members.contains(member_type_name)
    }

    pub fn possible_members_len(&self) -> usize {
        self.possible_members.len()
    }

    pub fn eq_field(&self, other: &Self) -> bool {
        self.data.type_name == other.data.type_name && self.data.field_name == other.data.field_name
    }

    pub fn possible_members(&self) -> Vec<&'graph str> {
        self.possible_members.as_vec()
    }

    pub fn set_possible_member(&mut self, possible_member: &'graph str) {
        self.possible_members = PossibleUnionMembers::One(possible_member);
    }

    pub fn set_shared_members(&mut self, shared_members: Rc<[&'graph str]>) {
        self.shared_members = Some(shared_members);
    }

    /// Whether objects of `member_type_name` can be here, given the members the subgraphs a path
    /// could take for this field all return.
    pub fn is_shared(&self, member_type_name: &str) -> bool {
        self.shared_members
            .as_ref()
            .is_none_or(|members| members.contains(&member_type_name))
    }

    fn narrow_to_member(&self, member_type_name: &'graph str) -> Self {
        Self {
            data: self.data,
            subgraph: self.subgraph,
            member_name: member_type_name,
            possible_members: PossibleUnionMembers::One(member_type_name),
            shared_members: self.shared_members.clone(),
        }
    }
}

impl PathSegment {
    pub fn new_root(edge: &EdgeReference) -> Self {
        Self {
            prev: None,
            depth: 1,
            edge_index: edge.id(),
            tail_node: edge.target(),
            cumulative_cost: edge.weight().cost(),
            requirement_tree: None,
            context_requirements: None,
            selection_attributes: None,
            condition: None,
            defer: None,
        }
    }
}

/// One edge a path takes, with what it requires, see `OperationPath::steps_after`.
pub(crate) struct PathStep {
    edge_index: EdgeIndex,
    requirement_tree: Option<Rc<QueryTreeNode>>,
    context_requirements: Vec<Rc<ContextRequirement>>,
}

#[derive(Clone)]
pub struct OperationPath<'graph> {
    pub root_node: NodeIndex,
    pub last_segment: Option<Rc<PathSegment>>,
    pub cost: u64,
    // The union context for the current path, if any.
    // If we hit a field returning a union, this will be set to the union context.
    // If we hit a field returning a non-union type, this will be cleared.
    pub union_context: Option<UnionContext<'graph>>,
    /// The types the path's last field holds, when a subgraph narrows it, like `media: [Book]`
    /// where it's `[Media]` elsewhere: the ones every subgraph the walker could take for the
    /// field returns, see `hold_narrowed_types`. Kept until the next field.
    pub held: Option<Rc<[&'graph str]>>,
}

impl Debug for OperationPath<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut out = f.debug_struct("");
        let mut out = out.field("cost", &self.cost);
        let edges = self.get_edges();

        if edges.is_empty() {
            out = out.field("empty", &true).field("head", &self.root_node);
        } else {
            out = out.field(
                "egdes",
                &edges
                    .iter()
                    .map(|i| format!("{:?}", i))
                    .collect::<Vec<String>>()
                    .join(" --> "),
            );
        }
        out.finish()
    }
}

impl<'graph> OperationPath<'graph> {
    pub fn new(root_node_index: NodeIndex, last_segment: Option<Rc<PathSegment>>) -> Self {
        Self {
            root_node: root_node_index,
            cost: last_segment
                .as_ref()
                .map_or(0, |segment| segment.cumulative_cost),
            last_segment,
            union_context: None,
            held: None,
        }
    }

    pub fn new_entrypoint(edge: &EdgeReference<'_>) -> Self {
        // The first "segment" conceptually starts after the first edge from root
        let path_segment = PathSegment::new_root(edge);
        let arc_path_segment = Rc::new(path_segment);

        OperationPath::new(edge.source(), Some(arc_path_segment))
    }

    /// The subgraphs the plan fetches the path's object from: the one it's in, and the ones it
    /// went through, with their keys, since the field that got it. And the nodes it came from.
    pub(crate) fn object_sources(&self, graph: &Graph<'_>) -> (Vec<Option<u16>>, Vec<NodeIndex>) {
        let subgraph = |node| graph.node(node).ok().and_then(|node| node.subgraph_index());
        let mut entered = vec![self
            .last_segment
            .as_ref()
            .and_then(|s| subgraph(s.tail_node))];
        let mut came_from = Vec::new();
        for segment in self.segments_rev() {
            if matches!(graph.edge(segment.edge_index), Ok(Edge::FieldMove(_))) {
                break;
            }
            if let Some(key) = &segment.requirement_tree {
                trips_in(graph, key, true, &mut entered);
            }
            if let Ok(head) = graph.get_edge_head(&segment.edge_index) {
                entered.push(subgraph(head));
                came_from.push(head);
            }
        }
        (entered, came_from)
    }

    /// What a path found for a requirement of `from` costs, with its trips into a subgraph
    /// `entered` has free: the fetch graph reads the field in the call it makes there anyway.
    /// `entered` is `from`'s `object_sources`.
    pub(crate) fn requirement_cost(
        &self,
        graph: &Graph<'_>,
        from: &Self,
        entered: &[Option<u16>],
    ) -> u64 {
        let start = from
            .last_segment
            .as_ref()
            .map_or(0, |segment| segment.depth);
        let mut entered = entered.to_vec();
        let mut free = 0;
        // from the start, while it's at the same object
        let mut after: Vec<&PathSegment> = self
            .segments_rev()
            .take_while(|segment| segment.depth > start)
            .collect();
        while let Some(segment) = after.pop() {
            // a move's key is read before it
            if let Some(key) = &segment.requirement_tree {
                trips_in(graph, key, true, &mut entered);
            }
            match graph.edge(segment.edge_index) {
                Ok(Edge::EntityMove(_)) => {
                    let subgraph = graph
                        .node(segment.tail_node)
                        .ok()
                        .and_then(|node| node.subgraph_index());
                    if entered.contains(&subgraph) {
                        free += NON_FIELD_MOVE_COST;
                    } else {
                        entered.push(subgraph);
                    }
                }
                Ok(Edge::FieldMove(_)) => break,
                _ => {}
            }
        }
        self.cost.saturating_sub(free)
    }

    /// What getting an edge's key or @requires costs on top of the edge, which only counts the
    /// fields. When they come from another subgraph, that's a trip, and a wave the plan waits for.
    ///
    /// The fetch graph makes one entity call per subgraph per object, so a trip into a subgraph
    /// the path already gets the object from is free. A @requires trip needs a key too, sent from
    /// where the object came from. When only the field's own subgraph has it, that subgraph is
    /// fetched for the key first and for the field after, a trip more.
    fn requirement_trips(
        &self,
        graph: &Graph<'_>,
        edge: &Edge<'_>,
        requirement: &QueryTreeNode,
    ) -> u64 {
        // most keys are fields of the subgraph the path is in, nothing to work out
        if !has_trip(graph, requirement) {
            return 0;
        }
        let subgraph = |node| graph.node(node).ok().and_then(|node| node.subgraph_index());
        let (mut entered, came_from) = self.object_sources(graph);
        let before = entered.len();
        let trips = trips_in(graph, requirement, true, &mut entered);
        if !matches!(edge, Edge::FieldMove(_)) || entered.len() == before {
            return trips;
        }
        // a trip the @requires opened, and no subgraph the object came from has its key
        let refetch = requirement.children.iter().any(|trip| {
            if !is_trip(graph, trip) || !entered[before..].contains(&subgraph(trip.node_index)) {
                return false;
            }
            let key: Vec<&str> = trip
                .requirements
                .iter()
                .flat_map(|key| &key.children)
                .filter_map(|field| match graph.edge(field.edge_from_parent?) {
                    Ok(Edge::FieldMove(field)) => Some(field.name),
                    _ => None,
                })
                .collect();
            !came_from.iter().any(|&node| {
                key.iter().all(|name| {
                    graph.edges_from(node).any(
                        |edge| matches!(edge.weight(), Edge::FieldMove(field) if field.name == *name),
                    )
                })
            })
        });
        trips + if refetch { NON_FIELD_MOVE_COST } else { 0 }
    }

    pub fn advance(
        &self,
        graph: &'graph Graph<'graph>,
        edge_ref: &EdgeReference<'graph>,
        requirement: Option<Rc<QueryTreeNode>>,
        context_requirements: Vec<Rc<ContextRequirement>>,
        target: &NavigationTarget,
    ) -> OperationPath<'graph> {
        let prev_cost = self.cost;
        let edge_cost = edge_ref.weight().cost();
        let trips = requirement.as_deref().map_or(0, |requirement| {
            self.requirement_trips(graph, edge_ref.weight(), requirement)
        });
        let new_cost = prev_cost
            + edge_cost
            + trips
            + context_requirements
                .iter()
                .map(|requirement| requirement.cost)
                .sum::<u64>();

        let new_segment_data = PathSegment {
            prev: self.last_segment.clone(),
            depth: self.last_segment.as_ref().map_or(0, |prev| prev.depth) + 1,
            tail_node: edge_ref.target(),
            edge_index: edge_ref.id(),
            cumulative_cost: new_cost,
            requirement_tree: requirement,
            context_requirements: (!context_requirements.is_empty())
                .then(|| context_requirements.into()),
            selection_attributes: match target {
                NavigationTarget::Field { attributes, .. } => Some(Rc::clone(attributes)),
                NavigationTarget::ConcreteType(_, _, attributes, _) => attributes.clone(),
            },
            condition: match target {
                NavigationTarget::Field { field, .. } => (*field).into(),
                NavigationTarget::ConcreteType(_, condition, ..) => condition.clone(),
            },
            defer: match target {
                NavigationTarget::Field { .. } => None,
                NavigationTarget::ConcreteType(.., defer) => *defer,
            },
        };
        let new_segment = Rc::new(new_segment_data);

        let union_context = match edge_ref.weight() {
            Edge::FieldMove(field_move) if field_move.is_leaf => None,
            Edge::FieldMove(_) => {
                let tail = graph.node(edge_ref.target()).ok();
                let union_data = tail.and_then(|tail| tail.union_members_data());
                let subgraph = tail.and_then(|tail| tail.subgraph_name());

                match (union_data, subgraph) {
                    (Some(union_data), Some(subgraph)) => Some(UnionContext {
                        data: union_data,
                        subgraph,
                        member_name: union_data.object_type_name,
                        possible_members: PossibleUnionMembers::All(
                            union_data.possible_members.as_slice(),
                        ),
                        shared_members: None,
                    }),
                    _ => None,
                }
            }
            Edge::AbstractMove(member_type_name) => self
                .union_context
                .as_ref()
                .map(|scope| scope.narrow_to_member(member_type_name)),
            Edge::EntityMove(_) | Edge::InterfaceObjectTypeMove(_) | Edge::ReentryMove(_) => None,
            _ => self.union_context.clone(),
        };

        OperationPath {
            root_node: self.root_node,
            cost: new_cost,
            last_segment: Some(new_segment),
            union_context,
            // the walker sets it for a field once it knows the paths it could take for it
            held: match edge_ref.weight() {
                Edge::FieldMove(_) => None,
                _ => self.held.clone(),
            },
        }
    }

    pub fn can_resolve_union_member(&self, member_type_name: &str) -> bool {
        self.union_context
            .as_ref()
            // If the union context is not present, it means we're not resolving things
            // for the field returning a union type,
            // therefore we don't limit members.
            .is_none_or(|scope| scope.can_resolve_member(member_type_name))
    }

    pub fn tail(&self) -> NodeIndex {
        self.last_segment
            .as_ref()
            .map_or(self.root_node, |segment| segment.tail_node)
    }

    pub fn before_segment(&self, graph: &'graph Graph, segment: &PathSegment) -> Self {
        let mut prefix = Self::new(self.root_node, segment.prev.clone());
        let tail = graph.node(prefix.tail()).expect("path node exists");
        if let (Some(data), Some(subgraph)) = (tail.union_members_data(), tail.subgraph_name()) {
            prefix.union_context = Some(UnionContext {
                data,
                subgraph,
                member_name: data.object_type_name,
                possible_members: PossibleUnionMembers::All(&data.possible_members),
                shared_members: None,
            });
        }
        prefix
    }

    /// The object type the path got down to since its last field, with `🔮 T` or `🔎 T`. Entity
    /// moves keep it, they're the same object in another subgraph. Most paths end with a field,
    /// so this usually looks at one segment.
    pub fn narrowed_to(&self, graph: &'graph Graph<'graph>) -> Option<&'graph str> {
        for segment in self.segments_rev() {
            match graph.edge(segment.edge_index).ok()? {
                Edge::AbstractMove(type_name) => return Some(type_name),
                Edge::InterfaceObjectTypeMove(type_move) => {
                    return Some(type_move.object_type_name)
                }
                Edge::EntityMove(_) | Edge::Selfie(_) => continue,
                _ => return None,
            }
        }
        None
    }

    /// The segments from the last one back to the first, without collecting them.
    pub fn segments_rev(&self) -> impl Iterator<Item = &PathSegment> {
        std::iter::successors(self.last_segment.as_deref(), |segment| {
            segment.prev.as_deref()
        })
    }

    /// The segments from the root to the tail.
    pub fn get_segments(&self) -> Vec<&PathSegment> {
        self.collect_from_root(|segment| segment)
    }

    pub fn get_edges(&self) -> Vec<EdgeIndex> {
        self.collect_from_root(|segment| segment.edge_index)
    }

    /// Walks the segments from the tail by reference, into one exactly-sized Vec, and flips it.
    fn collect_from_root<'a, T>(&'a self, map: impl Fn(&'a PathSegment) -> T) -> Vec<T> {
        let mut items =
            Vec::with_capacity(self.last_segment.as_ref().map_or(0, |s| s.depth as usize));
        let mut current = self.last_segment.as_deref();

        while let Some(segment) = current {
            items.push(map(segment));
            current = segment.prev.as_deref();
        }

        items.reverse();
        items
    }

    pub fn pretty_print(&self, graph: &Graph<'_>) -> String {
        let edges = self.get_edges();

        if edges.is_empty() {
            graph.node(self.root_node).unwrap().display_name()
        } else {
            edges
                .iter()
                .enumerate()
                .map(|(vec_index, edge_index)| graph.pretty_print_edge(*edge_index, vec_index > 0))
                .collect::<Vec<String>>()
                .join(" ")
        }
    }

    /**
     * Given an original path (source) and a path found to satisfy a requirement (target),
     * this function identifies the point where `target` diverges from `source` and
     * returns a new OperationPath representing only the divergent suffix of `target`.
     * The new path's root node will be the tail node of the last common segment,
     * and its cost will be relative to that divergence point.
     *
     * self: The original path from which the requirement check started.
     * other: The path found that satisfies (part of) the requirement.
     */
    pub fn build_requirement_continuation_path(&self, other: &OperationPath<'graph>) -> Self {
        let source_segments = self.get_segments();
        let target_segments = other.get_segments();

        // Index of the last common segment in the sequence
        let mut common_index: Option<usize> = None;
        let len = cmp::min(source_segments.len(), target_segments.len());

        for index in 0..len {
            if source_segments[index].edge_index == target_segments[index].edge_index {
                common_index = Some(index);
            } else {
                // Stop at the first difference
                break;
            }
        }

        let new_root_node: Option<NodeIndex>;
        let cost_offset: Option<u64>;

        match common_index {
            // No common segments after the initial root node.
            None => {
                new_root_node = Some(self.root_node);
                cost_offset = Some(0);
            }
            // The new path starts after the last common segment.
            // Its root is the tail node of that common segment.
            Some(common_idx) => {
                let last_common_segment = &target_segments[common_idx];
                new_root_node = Some(last_common_segment.tail_node);
                cost_offset = Some(last_common_segment.cumulative_cost);
            }
        }

        // Rebuild the suffix segments list from the target path
        let mut previous_new_segment: Option<Rc<PathSegment>> = None;

        for original_segment in target_segments
            .iter()
            .skip(common_index.map(|v| v + 1).unwrap_or(0))
        {
            // Cost relative to the new root node
            let new_cumulative_cost = original_segment.cumulative_cost - cost_offset.unwrap_or(0);

            let new_segment_data = PathSegment {
                depth: previous_new_segment.as_ref().map_or(0, |prev| prev.depth) + 1,
                prev: previous_new_segment.take(),
                cumulative_cost: new_cumulative_cost,
                edge_index: original_segment.edge_index,
                requirement_tree: original_segment.requirement_tree.clone(),
                context_requirements: original_segment.context_requirements.clone(),
                tail_node: original_segment.tail_node,
                selection_attributes: original_segment.selection_attributes.clone(),
                condition: original_segment.condition.clone(),
                defer: original_segment.defer,
            };

            previous_new_segment = Some(Rc::new(new_segment_data));
        }

        OperationPath::new(new_root_node.unwrap(), previous_new_segment)
            // The requirement continuation reuses other's tail, so it also must reuse its union context
            .with_field_context(other.union_context.clone(), other.held.clone())
    }

    /// The steps this path takes after `start`, when it goes on from it: the edge of each,
    /// with what it requires. `None` when it doesn't start with `start`.
    pub(crate) fn steps_after(&self, start: &OperationPath<'graph>) -> Option<Vec<PathStep>> {
        let start_depth = start
            .last_segment
            .as_ref()
            .map_or(0, |segment| segment.depth);
        let mut steps = Vec::new();
        let mut segment = self.last_segment.as_ref();
        while let Some(current) = segment.filter(|segment| segment.depth > start_depth) {
            steps.push(PathStep {
                edge_index: current.edge_index,
                requirement_tree: current.requirement_tree.clone(),
                context_requirements: current
                    .context_requirements
                    .as_deref()
                    .map(<[_]>::to_vec)
                    .unwrap_or_default(),
            });
            segment = current.prev.as_ref();
        }
        let same_start = match (segment, start.last_segment.as_ref()) {
            (Some(ours), Some(theirs)) => Rc::ptr_eq(ours, theirs),
            (None, None) => self.root_node == start.root_node,
            _ => false,
        };
        steps.reverse();
        same_start.then_some(steps)
    }

    /// The edges this path takes after `start`, the path it went on from. Last one first.
    pub(crate) fn edges_after(
        &self,
        start: &OperationPath<'graph>,
    ) -> impl Iterator<Item = EdgeIndex> + '_ {
        let start_depth = start
            .last_segment
            .as_ref()
            .map_or(0, |segment| segment.depth);
        self.segments_rev()
            .take_while(move |segment| segment.depth > start_depth)
            .map(|segment| segment.edge_index)
    }

    /// This path, going on with `steps` taken from another path, see `steps_after`.
    pub(crate) fn replay(
        &self,
        graph: &'graph Graph<'graph>,
        steps: &[PathStep],
        target: &NavigationTarget,
    ) -> OperationPath<'graph> {
        let mut path = self.clone();
        for step in steps {
            path = path.advance(
                graph,
                &graph.edge_reference(step.edge_index),
                step.requirement_tree.clone(),
                step.context_requirements.clone(),
                target,
            );
        }
        path
    }

    fn with_field_context(
        mut self,
        scope: Option<UnionContext<'graph>>,
        held: Option<Rc<[&'graph str]>>,
    ) -> Self {
        self.union_context = scope;
        self.held = held;
        self
    }
}

/// Whether `node` is an entity call into another subgraph.
fn is_trip(graph: &Graph<'_>, node: &QueryTreeNode) -> bool {
    node.edge_from_parent.is_some_and(|edge| {
        matches!(
            graph.edge(edge),
            Ok(Edge::EntityMove(_) | Edge::InterfaceObjectTypeMove(_))
        )
    })
}

/// Whether a requirement tree goes to another subgraph anywhere.
fn has_trip(graph: &Graph<'_>, node: &QueryTreeNode) -> bool {
    is_trip(graph, node)
        || node.requirements.iter().any(|node| has_trip(graph, node))
        || node.children.iter().any(|node| has_trip(graph, node))
}

/// What the trips in a requirement tree cost, a call with its key each, the fields are counted
/// by whoever needs the tree. `at_object` is whether the node is still at the object the tree
/// starts from. There, a trip into a subgraph in `entered` is the same call, and free, a new one
/// goes in `entered`. Below a field, it's another object, and every trip counts.
fn trips_in(
    graph: &Graph<'_>,
    node: &QueryTreeNode,
    at_object: bool,
    entered: &mut Vec<Option<u16>>,
) -> u64 {
    let mut cost = 0;
    let mut children_at_object = at_object;
    if let Some(edge) = node.edge_from_parent.and_then(|edge| graph.edge(edge).ok()) {
        match edge {
            Edge::EntityMove(_) | Edge::InterfaceObjectTypeMove(_) => {
                let subgraph = graph
                    .node(node.node_index)
                    .ok()
                    .and_then(|node| node.subgraph_index());
                if !at_object {
                    cost += edge.cost();
                } else if !entered.contains(&subgraph) {
                    cost += edge.cost();
                    entered.push(subgraph);
                }
            }
            Edge::FieldMove(_) => children_at_object = false,
            _ => {}
        }
    }
    // a move's key is read before it, at the object it starts from
    for requirement in &node.requirements {
        cost += trips_in(graph, requirement, at_object, entered);
    }
    for child in &node.children {
        cost += trips_in(graph, child, children_at_object, entered);
    }
    cost
}
