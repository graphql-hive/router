use crate::query_planner::ast::defer::DeferId;
use petgraph::graph::{EdgeIndex, NodeIndex};
use std::rc::Rc;
use tracing::{instrument, trace};

use crate::query_planner::{
    ast::{arguments::ArgumentsMap, merge_path::Condition},
    graph::{error::GraphError, Graph},
    planner::walker::path::{ContextRequirement, OperationPath, PathSegment, SelectionAttributes},
};

use super::query_tree::QueryTree;

/// Represents the position of a mutation root field,
/// in the operation's selection set.
pub type MutationFieldPosition = Option<usize>;

#[derive(Debug, Clone)]
pub struct QueryTreeNode {
    /// The underlying graph node this query tree node corresponds to
    pub node_index: NodeIndex,
    /// The edge from the parent QueryTreeNode that led to this node (null for root)
    pub edge_from_parent: Option<EdgeIndex>,
    /// Nodes required to execute the move
    pub requirements: Vec<Rc<QueryTreeNode>>,
    /// Only set on nodes that deal with `@fromContext`, the rest pay a pointer for it.
    pub context: Option<Box<NodeContext>>,
    pub children: Vec<Rc<QueryTreeNode>>,
    pub selection_attributes: Option<Rc<SelectionAttributes>>,
    pub condition: Option<Condition>,
    /// The deferred part that starts here, see `PathSegment::defer`.
    pub defer: Option<DeferId>,
    /// Distinguishes nodes originating from different top-level mutation fields.
    pub mutation_field_position: MutationFieldPosition,
}

#[derive(Debug, Clone, Default)]
pub struct NodeContext {
    /// Trees that fetch the context values for the fields below this node
    pub requirements: Vec<Rc<QueryTreeNode>>,
    /// The contextual argument a context requirement tree is for
    pub coordinate: Option<(EdgeIndex, usize)>,
    /// Context values this node's field needs
    pub resolved_requirements: Vec<Rc<ContextRequirement>>,
}

/// What makes two nodes the same one when trees merge, without their children and requirements.
/// A path segment has one too, for the node it would become, so merging a path straight into a
/// tree, and costing that, match children the way merging the path's tree would.
#[derive(Clone, Copy)]
pub(crate) struct MergeIdentity<'a> {
    node_index: NodeIndex,
    edge_from_parent: Option<EdgeIndex>,
    mutation_field_position: MutationFieldPosition,
    condition: Option<&'a Condition>,
    context_coordinate: Option<(EdgeIndex, usize)>,
    selection_attributes: &'a Option<Rc<SelectionAttributes>>,
    defer: Option<DeferId>,
}

impl<'a> MergeIdentity<'a> {
    /// Whether `node` merges into one with this, cheapest checks first: most children differ in
    /// the graph node already. Every child lookup of the planner calls it, so the part that
    /// rejects most of them stays small enough to inline, and the rest is its own function.
    #[inline]
    pub(crate) fn matches(&self, node: &QueryTreeNode) -> bool {
        self.node_index == node.node_index
            && self.edge_from_parent == node.edge_from_parent
            && self.matches_the_rest(node)
    }

    /// [`Self::matches`] for a node at the same graph node, over the same edge.
    #[inline(never)]
    fn matches_the_rest(&self, node: &QueryTreeNode) -> bool {
        self.mutation_field_position == node.mutation_field_position
            && self.condition == node.condition.as_ref()
            && self.context_coordinate == node.context_coordinate()
            && *self.selection_attributes == node.selection_attributes
            && self.defer == node.defer
    }

    /// The node `QueryTreeNode::from_path_segment_sequences` makes of `segment`, with `position`
    /// already only on the first one. Context requirements never get a coordinate there.
    pub(crate) fn of_segment(
        segment: &'a PathSegment,
        tail_node_index: NodeIndex,
        position: MutationFieldPosition,
    ) -> Self {
        Self {
            node_index: tail_node_index,
            edge_from_parent: Some(segment.edge_index),
            mutation_field_position: position,
            condition: segment.condition.as_ref(),
            context_coordinate: None,
            selection_attributes: &segment.selection_attributes,
            defer: segment.defer,
        }
    }
}

/// Nodes are equal when they merge into one, see `MergeIdentity`.
impl PartialEq for QueryTreeNode {
    fn eq(&self, other: &Self) -> bool {
        self.merge_identity().matches(other)
    }
}

pub(crate) fn merge_query_tree_node_list(
    target_list: &mut Vec<Rc<QueryTreeNode>>,
    source_list: &[Rc<QueryTreeNode>],
) {
    if source_list.is_empty() {
        return; // nothing to merge from the source
    }

    for source_node in source_list.iter() {
        let matching_target_node = target_list
            .iter_mut()
            .find(|target_node| target_node.as_ref() == source_node.as_ref());

        match matching_target_node {
            Some(target_node) => {
                let target_node_mut = Rc::make_mut(target_node);
                target_node_mut.merge_nodes(source_node.as_ref());
            }
            None => {
                // No match found, add a clone of the source Rc to the target list.
                target_list.push(Rc::clone(source_node));
            }
        }
    }
}

impl QueryTreeNode {
    pub fn new(
        node_index: &NodeIndex,
        edge_from_parent: Option<&EdgeIndex>,
        selection_attributes: Option<&Rc<SelectionAttributes>>,
        condition: Option<&Condition>,
    ) -> Self {
        QueryTreeNode {
            node_index: *node_index,
            edge_from_parent: edge_from_parent.cloned(),
            requirements: Vec::new(),
            context: None,
            children: Vec::new(),
            selection_attributes: selection_attributes.cloned(),
            mutation_field_position: None,
            condition: condition.cloned(),
            defer: None,
        }
    }

    pub fn context_requirements(&self) -> &[Rc<QueryTreeNode>] {
        self.context
            .as_ref()
            .map_or(&[], |context| &context.requirements)
    }

    pub fn resolved_context_requirements(&self) -> &[Rc<ContextRequirement>] {
        self.context
            .as_ref()
            .map_or(&[], |context| &context.resolved_requirements)
    }

    pub(crate) fn merge_identity(&self) -> MergeIdentity<'_> {
        MergeIdentity {
            node_index: self.node_index,
            edge_from_parent: self.edge_from_parent,
            mutation_field_position: self.mutation_field_position,
            condition: self.condition.as_ref(),
            context_coordinate: self.context_coordinate(),
            selection_attributes: &self.selection_attributes,
            defer: self.defer,
        }
    }

    pub fn context_coordinate(&self) -> Option<(EdgeIndex, usize)> {
        self.context.as_ref()?.coordinate
    }

    pub fn context_mut(&mut self) -> &mut NodeContext {
        self.context.get_or_insert_default()
    }

    pub fn selection_arguments(&self) -> Option<&ArgumentsMap> {
        self.selection_attributes
            .as_ref()
            .and_then(|v| v.arguments.as_ref())
    }

    pub fn selection_alias(&self) -> Option<&str> {
        self.selection_attributes
            .as_ref()
            .and_then(|v| v.alias.as_deref())
    }

    pub fn new_root(node_index: &NodeIndex) -> Self {
        QueryTreeNode::new(node_index, None, None, None)
    }

    pub fn merge_nodes(&mut self, other: &Self) {
        merge_query_tree_node_list(&mut self.children, &other.children);
        merge_query_tree_node_list(&mut self.requirements, &other.requirements);
        let Some(other_context) = &other.context else {
            return;
        };
        let context = self.context_mut();
        merge_query_tree_node_list(&mut context.requirements, &other_context.requirements);
        for requirement in &other_context.resolved_requirements {
            if !context.resolved_requirements.iter().any(|existing| {
                existing.argument == requirement.argument
                    && existing.selection == requirement.selection
                    && existing.levels == requirement.levels
            }) {
                context.resolved_requirements.push(Rc::clone(requirement));
            }
        }
    }

    pub fn from_paths(
        graph: &Graph<'_>,
        paths: &[OperationPath],
    ) -> Result<Option<Rc<Self>>, GraphError> {
        // the first path's tree, with the others merged into it in order
        let mut trees = paths
            .iter()
            .map(|path| QueryTree::from_path(graph, path, None));
        let Some(first) = trees.next() else {
            return Ok(None);
        };
        let mut root = first?.root;
        for tree in trees {
            Rc::make_mut(&mut root).merge_nodes(&tree?.root);
        }
        Ok(Some(root))
    }

    #[instrument(level = "trace",skip(graph, segments), fields(
      total_segments = segments.len()
    ))]
    pub(crate) fn from_path_segment_sequences(
        graph: &Graph<'_>,
        segments: &[&PathSegment],
        current_index: usize,
        mutation_field_position: MutationFieldPosition,
    ) -> Result<Option<Rc<Self>>, GraphError> {
        if current_index >= segments.len() {
            return Ok(None);
        }

        let segment_at_index: &PathSegment = segments[current_index];
        let edge_at_index = &segment_at_index.edge_index;
        let requirements_tree_at_index = &segment_at_index.requirement_tree;
        let selection_attributes_at_index = &segment_at_index.selection_attributes;

        trace!(
            "Processing edge: {}",
            graph.pretty_print_edge(*edge_at_index, false)
        );

        // Creates the QueryTreeNode representing the state after traversing this edge
        let tail_node_index = segment_at_index.tail_node();
        let mut tree_node = QueryTreeNode::new(
            &tail_node_index,
            Some(edge_at_index),
            (*selection_attributes_at_index).as_ref(),
            segment_at_index.condition.as_ref(),
        );
        tree_node.defer = segment_at_index.defer;

        // Only apply the position to the first node created from the segments
        if current_index == 0 {
            tree_node.mutation_field_position = mutation_field_position;
        }

        if let Some(requirements_tree_arc) = requirements_tree_at_index {
            tree_node
                .requirements
                .push(Rc::clone(requirements_tree_arc));
        }

        if !segment_at_index.context_requirements().is_empty() {
            tree_node.context_mut().resolved_requirements =
                segment_at_index.context_requirements().to_vec();
        }
        for (index, segment) in segments.iter().enumerate().skip(current_index + 1) {
            for requirement in segment.context_requirements() {
                if index.checked_sub(requirement.segments_back) == Some(current_index) {
                    merge_query_tree_node_list(
                        &mut tree_node.context_mut().requirements,
                        &[Rc::clone(&requirement.tree)],
                    );
                }
            }
        }

        let subsequent_query_tree_node =
            Self::from_path_segment_sequences(graph, segments, current_index + 1, None)?;

        match subsequent_query_tree_node {
            Some(subsequent_query_tree_node) => {
                trace!("Adding subsequent step as child");
                tree_node.children.push(subsequent_query_tree_node);
            }
            None => {
                trace!("No subsequent steps (leaf or end of path)");
            }
        }
        Ok(Some(Rc::new(tree_node)))
    }

    #[instrument(level = "trace",skip_all, fields(
      root_node = graph.pretty_print_node(root_node_index),
      segments_count = segments.len()
    ))]
    pub fn create_root_for_path_sequences(
        graph: &Graph<'_>,
        root_node_index: &NodeIndex,
        segments: &[&PathSegment],
        mutation_field_position: MutationFieldPosition,
    ) -> Result<QueryTreeNode, GraphError> {
        trace!(
            "Building root query tree node: {}",
            graph.pretty_print_node(root_node_index)
        );

        let mut root_tree_node = Self::new_root(root_node_index);

        if segments.is_empty() {
            trace!("Path has no edges beyond the root.");
        } else {
            let subsequent_node = QueryTreeNode::from_path_segment_sequences(
                graph,
                segments,
                0,
                mutation_field_position,
            )?;

            if let Some(subsequent_node) = subsequent_node {
                root_tree_node.children.push(subsequent_node);
            }
        }

        Ok(root_tree_node)
    }
}

#[cfg(test)]
#[cfg(target_pointer_width = "64")]
mod size_tests {
    use super::*;
    use std::mem::size_of;

    #[test]
    fn planner_structs_stay_small() {
        // pathfinding makes a lot of these, so growing them makes planning slower
        for (name, actual, expected) in [
            ("PathSegment", size_of::<PathSegment>(), 112),
            ("QueryTreeNode", size_of::<QueryTreeNode>(), 144),
        ] {
            assert_eq!(
                actual, expected,
                "{name} is {actual} B, expected {expected} B"
            );
        }
    }
}
