use ahash::{HashMap, HashMapExt, HashSet};
use std::collections::{BTreeSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use petgraph::{graph::NodeIndex, Direction};
use rustc_hash::FxHasher;
use tracing::{instrument, trace};

use crate::query_planner::ast::merge_path::Condition;
use crate::query_planner::planner::fetch::fetch_step_data::FetchStepFlags;
use crate::query_planner::planner::fetch::selections::FetchStepSelections;
use crate::query_planner::state::supergraph_state::{SupergraphState, TypeNode};
use crate::query_planner::{
    ast::merge_path::{MergePath, Segment},
    planner::fetch::{
        error::FetchGraphError,
        fetch_graph::FetchGraph,
        fetch_step_data::FetchStepData,
        optimize::utils::{hash_response_path, perform_fetch_step_merge, MergedSteps},
    },
};

/// A coarse grouping key, `can_be_batched_with` is the check: the kind, subgraph, path without
/// its type conditions, length, where the type conditions are and under what, and whether it's
/// for `@requires`. `None` for a step that can't batch with anything, so it's left out rather than
/// checked against every sibling.
fn batch_key(step: &FetchStepData) -> Option<u64> {
    if !step.is_entity_call()
        || step
            .flags
            .contains(FetchStepFlags::CONNECTOR_LIST_ENTITY_SPLIT)
        || has_stacked_type_conditions(&step.response_path)
    {
        return None;
    }
    let mut hasher = FxHasher::default();
    step.kind.hash(&mut hasher);
    step.service_name.hash(&mut hasher);
    hash_response_path(&step.response_path, true, false, &mut hasher);
    step.response_path.len().hash(&mut hasher);
    for (position, segment) in step.response_path.inner.iter().enumerate() {
        if let Segment::TypeCondition(_, condition) = segment {
            position.hash(&mut hasher);
            condition.hash(&mut hasher);
        }
    }
    step.flags
        .contains(FetchStepFlags::USED_FOR_REQUIRES)
        .hash(&mut hasher);
    Some(hasher.finish())
}

impl FetchGraph {
    /// Batches sibling entity fetches that only differ by type conditions.
    ///
    /// 1. Find compatible sibling fetches
    /// 2. Merge them into fewer multi-type fetches
    /// 3. Update response_path so Flatten(path) still extracts correct data
    ///
    /// We keep type conditions, and drop one only when the merged types are every type the
    /// value at that path position can be, and it has no `@include`/`@skip`.
    ///
    /// Example: at `products.@.reviews.@.product`, if `Product` is `Book | Magazine`, then
    /// merging `|[Book]` and `|[Magazine]` can drop the type condition at that slot.
    #[instrument(level = "trace", skip_all)]
    pub(crate) fn batch_multi_type(
        &mut self,
        supergraph: &SupergraphState,
    ) -> Result<(), FetchGraphError> {
        let root_type = supergraph
            .root_type_name(Some(&self.operation_kind))
            .map_err(|err| FetchGraphError::Internal(err.to_string()))?;
        let root_index = self
            .root_index
            .ok_or(FetchGraphError::NonSingleRootStep(0))?;
        // Breadth-First Search (BFS) starting from the root node.
        let mut queue = VecDeque::from([root_index]);
        let mut merged_steps = MergedSteps::default();

        while let Some(parent_index) = queue.pop_front() {
            let parent_index = merged_steps.resolve(parent_index);
            // We only batch child steps that share the same parent.
            let siblings_indices = self
                .graph
                .neighbors_directed(parent_index, Direction::Outgoing)
                .collect::<Vec<NodeIndex>>();

            // The map is for lookup; keeping groups in a Vec preserves sibling order and
            // therefore deterministic merge/selection order across planner instances.
            let mut group_indexes = HashMap::<u64, usize>::new();
            let mut groups = Vec::<Vec<NodeIndex>>::new();
            for sibling_index in &siblings_indices {
                queue.push_back(*sibling_index);

                if self.graph.node_weight(*sibling_index).is_none() {
                    continue;
                }

                let Some(group_key) = batch_key(self.get_step_data(*sibling_index)?) else {
                    continue;
                };
                let group_index = match group_indexes.get(&group_key) {
                    Some(&group_index) => group_index,
                    None => {
                        let group_index = groups.len();
                        group_indexes.insert(group_key, group_index);
                        groups.push(Vec::new());
                        group_index
                    }
                };
                groups[group_index].push(*sibling_index);
            }

            // If each candidate group contains only one step, no pair can be batched.
            if !groups.iter().any(|group| group.len() > 1) {
                continue;
            }

            for group in groups {
                let mut targets = Vec::<NodeIndex>::new();

                for source_index in group {
                    if self.graph.node_weight(source_index).is_none() {
                        continue;
                    }

                    let mut merged = false;
                    for target_index in &targets {
                        if self.graph.node_weight(*target_index).is_none() {
                            continue;
                        }

                        trace!(
                            "checking if [{}] and [{}] can be batched",
                            target_index.index(),
                            source_index.index()
                        );

                        // Revalidate because previous merges may change step compatibility.
                        let can_still_batch = {
                            let left = self.get_step_data(*target_index)?;
                            let right = self.get_step_data(source_index)?;
                            left.can_be_batched_with(right, supergraph)
                        };

                        // After the cheaper check, as it walks the graph.
                        if !can_still_batch
                            || self.is_ancestor_or_descendant(*target_index, source_index)
                        {
                            continue;
                        }

                        trace!(
                            "Found multi-type batching optimization: [{}] <- [{}]",
                            target_index.index(),
                            source_index.index()
                        );

                        let (me, other) =
                            self.get_pair_of_steps_mut(*target_index, source_index)?;
                        let original_me_path = me.response_path.clone();
                        let original_other_path = other.response_path.clone();

                        // Declare the source types on the target so subsequent compatible
                        // merges can add selections for those types.
                        for (input_type_name, _) in other.input.iter_selections() {
                            me.input.declare_known_type(input_type_name);
                        }
                        for (output_type_name, _) in other.output.iter_selections() {
                            me.output.declare_known_type(output_type_name);
                        }

                        perform_fetch_step_merge(*target_index, source_index, self, true)?;

                        let merged_step = self.get_step_data_mut(*target_index)?;
                        // After merge, update the path so Flatten(path) is correct.
                        // Example:
                        //   `me`     path: products.[Book].reviews
                        //   `other`  path: products.[User].reviews
                        //   `merged` path: products.[Book|User].reviews (or stripped if fully covered)
                        //
                        // Without recomputing this path, merged results can be flattened
                        // at the wrong location.
                        merged_step.response_path = merge_batched_response_paths(
                            &original_me_path,
                            &original_other_path,
                            &|position| {
                                possible_types_at(
                                    supergraph,
                                    root_type,
                                    &original_me_path,
                                    position,
                                )
                            },
                        );
                        if merged_step.is_fetching_multiple_types() {
                            merged_step.move_condition_to_path_types();
                        }

                        merged_steps.record(source_index, *target_index);
                        merged = true;
                        break;
                    }

                    if !merged {
                        targets.push(source_index);
                    }
                }
            }
        }

        Ok(())
    }
}

/// Whether `type_names` are every type the objects at `position` of `path` can be.
fn covers_possible_types(
    supergraph: &SupergraphState,
    root_type: &str,
    path: &MergePath,
    position: usize,
    type_names: &BTreeSet<String>,
) -> bool {
    possible_types_at(supergraph, root_type, path, position).is_some_and(|possible_types| {
        possible_types
            .iter()
            .all(|type_name| type_names.contains(type_name))
    })
}

impl FetchGraph {
    /// Finishes the entity calls that took the objects at several spots or of several types while
    /// the graph was built, see `Batch` in the builder, like batching them here would: a type
    /// condition that took several types goes when it's every type the objects there can be, and
    /// a condition on the call moves to the types under the type condition.
    pub(crate) fn finish_batched_steps(
        &mut self,
        steps: impl IntoIterator<Item = NodeIndex>,
        supergraph: &SupergraphState,
    ) -> Result<(), FetchGraphError> {
        let root_type = supergraph
            .root_type_name(Some(&self.operation_kind))
            .map_err(|err| FetchGraphError::Internal(err.to_string()))?;
        for index in steps {
            let step = self.get_step_data_mut(index)?;
            // a type that has nothing to fetch, its fields went to other calls
            let empty: Vec<String> = step
                .output
                .iter_selections()
                .filter(|(_, output)| output.is_empty())
                .map(|(type_name, _)| type_name.clone())
                .collect();
            if empty.len() < step.output.iter_selections().count() {
                for type_name in &empty {
                    step.output.remove_definition(type_name);
                    step.input.remove_definition(type_name);
                }
                if let Some(Segment::TypeCondition(type_names, condition)) =
                    step.response_path.last()
                {
                    let mut type_names = BTreeSet::clone(type_names);
                    type_names.retain(|type_name| !empty.contains(type_name));
                    let segment = Segment::TypeCondition(Rc::new(type_names), condition.clone());
                    step.response_path = step
                        .response_path
                        .with_segment_at(step.response_path.len() - 1, segment);
                }
            }
            // the type condition at the end goes when its types are every type there. Others
            // stay until the merges are done: what a step merged into its parent takes goes
            // under each of their types, see `strip_exhaustive_type_conditions`.
            if let Some((Segment::TypeCondition(type_names, None), rest)) =
                step.response_path.inner.split_last()
            {
                let position = rest
                    .iter()
                    .filter(|segment| !matches!(segment, Segment::TypeCondition(..)))
                    .count();
                if type_names.len() > 1
                    && covers_possible_types(
                        supergraph,
                        root_type,
                        &step.response_path,
                        position,
                        type_names,
                    )
                {
                    step.response_path = MergePath::new(rest.to_vec());
                }
            }
            if !step.is_fetching_multiple_types() {
                continue;
            }
            step.move_condition_to_path_types();
        }
        Ok(())
    }
}

impl FetchGraph {
    /// Drops a type condition that took several types, while the graph was built, when they're
    /// every type the objects there can be, like batching does as it merges. After the merges:
    /// until then, see `add_at_each_path`, merging a step into its parent needs to know them.
    pub(crate) fn strip_exhaustive_type_conditions(
        &mut self,
        supergraph: &SupergraphState,
    ) -> Result<(), FetchGraphError> {
        let root_type = supergraph
            .root_type_name(Some(&self.operation_kind))
            .map_err(|err| FetchGraphError::Internal(err.to_string()))?;
        for step in self.graph.node_weights_mut() {
            let several_types = step.response_path.inner.iter().any(|segment| {
                matches!(segment, Segment::TypeCondition(type_names, None) if type_names.len() > 1)
            });
            if !several_types {
                continue;
            }
            let original = step.response_path.clone();
            let mut position = 0;
            let mut kept = Vec::with_capacity(original.len());
            for segment in original.inner.iter() {
                match segment {
                    Segment::TypeCondition(type_names, None)
                        if type_names.len() > 1
                            && covers_possible_types(
                                supergraph, root_type, &original, position, type_names,
                            ) => {}
                    Segment::TypeCondition(..) => kept.push(segment.clone()),
                    segment => {
                        position += 1;
                        kept.push(segment.clone());
                    }
                }
            }
            if kept.len() != original.len() {
                step.response_path = MergePath::new(kept);
            }
        }
        Ok(())
    }
}

/// Every object type the value at slot `position` of `path` can be, the way
/// `merge_batched_response_paths` counts slots: fields and lists, not type conditions. `None` when
/// its type can't be worked out, and then nothing gets stripped there. Borrowed from the
/// supergraph, and only for the slot asked about: working out every slot for every merge was
/// most of what a merge cost.
fn possible_types_at<'a>(
    supergraph: &'a SupergraphState,
    root_type: &'a str,
    path: &MergePath,
    position: usize,
) -> Option<&'a HashSet<String>> {
    // The named type of the value at the current slot, and the type condition on it.
    let mut current_type = Some(root_type);
    let mut type_condition: Option<&BTreeSet<String>> = None;
    let mut slot = 0;

    for segment in path.inner.iter() {
        match segment {
            Segment::TypeCondition(type_names, _) => {
                type_condition = Some(type_names);
                continue;
            }
            Segment::List => slot += 1,
            Segment::Field(field, _, _) => {
                let field_type = |parent_type: &str| {
                    supergraph.field_return_type_name(parent_type, field.field_name())
                };
                current_type = match type_condition {
                    // under `[T1|T2]` the field can return another type on each, like `[XY]` on
                    // `T1` and `[XYZ]` on `T2`: only one they all agree on is known
                    Some(type_names) => {
                        let mut types = type_names.iter().map(|name| field_type(name));
                        let first = types.next().flatten();
                        first.filter(|_| types.all(|other| other == first))
                    }
                    None => current_type.and_then(field_type),
                };
                type_condition = None;
                slot += 1;
            }
        }
        if slot == position {
            return current_type
                .and_then(|type_name| supergraph.all_possible_types(type_name))
                // An interface nothing implements has an empty set. "Every type is merged" would
                // be true for it, so leave it out and keep the type condition.
                .filter(|possible_types| !possible_types.is_empty());
        }
    }

    None
}

/// Whether two calls' response paths can be one call's: the same once the type conditions are
/// left out, of one length, with type conditions at the same spots under the same `@skip` or
/// `@include`, and other types at one spot at most. `a.@.b` and `a.@.b.c` can't, nor
/// `a.@|[Book].b` and `a.@.b`, nor `|[Book] @skip(if: $x)` and `|[Book]`. `[A].child[X]` and
/// `[B].child[Y]` can't either: `[A|B].child[X|Y]` also reads the Y children of A and the X
/// children of B.
fn paths_batch(left: &MergePath, right: &MergePath) -> bool {
    if left.len() != right.len() || !left.eq_without_type_castings(right) {
        return false;
    }
    let mut slots_with_other_types = 0;
    for pair in left.inner.iter().zip(right.inner.iter()) {
        match pair {
            (
                Segment::TypeCondition(left_types, left_condition),
                Segment::TypeCondition(right_types, right_condition),
            ) => {
                if left_condition != right_condition {
                    return false;
                }
                if left_types != right_types {
                    slots_with_other_types += 1;
                    if slots_with_other_types > 1 {
                        return false;
                    }
                }
            }
            (Segment::TypeCondition(..), _) | (_, Segment::TypeCondition(..)) => return false,
            _ => {}
        }
    }
    true
}

fn merge_batched_response_paths<'a>(
    me: &MergePath,
    other: &MergePath,
    possible_types_at: &dyn Fn(usize) -> Option<&'a HashSet<String>>,
) -> MergePath {
    // Merge rule at each slot (type-condition part only):
    // - If non-type-condition shape differs -> keep `me` unchanged
    // - If both sides already have the same type condition -> keep it
    // - If merged type set is every possible type there -> strip it
    // - Otherwise -> keep merged type set
    //
    // Strip example:
    //   merged types: {Book, Magazine}
    //   possible types: {Book, Magazine}
    //   result: no type-condition segment at this slot.
    //
    // Keep example:
    //   merged types: {Book, User}
    //   possible types: {Book, User, Magazine}
    //   result: keep |[Book|User] at this slot.
    //
    // A type condition keeps its `@include`/`@skip`, and one that has it is never stripped.
    // The fetch runs only when the condition holds, like `... on Product @include(if: $a)`.
    // Its parent only fetches the keys when `$a` is true, so without `$a`, the fetch would
    // send representations without `__typename`.
    //
    // We merge only type-condition information and keep the rest of the path identical.
    /// The types of the type conditions at `idx`, `None` when there's none, and the first
    /// condition on them.
    fn consume_type_conditions<'a>(
        path: &'a MergePath,
        idx: &mut usize,
    ) -> (Option<BTreeSet<&'a str>>, Option<&'a Condition>) {
        let mut type_condition_members: Option<BTreeSet<&str>> = None;
        let mut condition = None;

        while let Some(Segment::TypeCondition(type_names, type_condition)) = path.inner.get(*idx) {
            type_condition_members
                .get_or_insert_default()
                .extend(type_names.iter().map(|s| s.as_str()));
            condition = condition.or(type_condition.as_ref());
            *idx += 1;
        }

        (type_condition_members, condition)
    }

    /// The type condition at a spot where both sides have one, `None` when it goes.
    fn merged_type_condition_segment<'a, 'p>(
        non_type_condition_position: usize,
        me_types: BTreeSet<&'p str>,
        mut other_types: BTreeSet<&'p str>,
        condition: Option<&Condition>,
        possible_types_at: &dyn Fn(usize) -> Option<&'a HashSet<String>>,
    ) -> Option<Segment> {
        // If both sides had the same type condition already (for example |[Agency]),
        // keep it to preserve type-conditioned extraction semantics.
        // Example: dropping |[Agency] can send Self/Group values to agency fetches.
        let type_condition_changed = me_types != other_types;
        let mut merged_type_condition_members = me_types;
        merged_type_condition_members.append(&mut other_types);
        if merged_type_condition_members.is_empty() {
            return None;
        }

        // Strip the type condition only when the merged types are every type the value there
        // can be. What the siblings happen to ask for isn't enough: with `Animal` being
        // `Cat | Dog | Bird`, dropping `|[Cat|Dog]` would send birds too.
        if type_condition_changed
            && condition.is_none()
            && possible_types_at(non_type_condition_position).is_some_and(|possible_types| {
                possible_types
                    .iter()
                    .all(|type_name| merged_type_condition_members.contains(type_name.as_str()))
            })
        {
            return None;
        }

        Some(Segment::TypeCondition(
            Rc::new(
                merged_type_condition_members
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
            ),
            condition.cloned(),
        ))
    }

    // If non-type-condition parts differ, do not merge.
    // Example: a.@.b vs a.c.b.
    if !me.eq_without_type_castings(other) {
        return me.clone();
    }
    // Final merged path.
    let mut merged = Vec::<Segment>::new();
    // Current position in each path while we walk them together.
    let mut me_idx = 0;
    let mut other_idx = 0;
    let mut non_type_condition_position = 0;

    loop {
        // Read all type-condition segments at the current position from both paths.
        // Both have the same `@include`/`@skip` there, see `can_be_batched_with`.
        let (me_types, condition) = consume_type_conditions(me, &mut me_idx);
        let (other_types, _) = consume_type_conditions(other, &mut other_idx);

        // A type condition stays only when both sides have one here, with both sides' types,
        // like Book + User, unless they're every type there.
        if let (Some(me_types), Some(other_types)) = (me_types, other_types) {
            if let Some(segment) = merged_type_condition_segment(
                non_type_condition_position,
                me_types,
                other_types,
                condition,
                possible_types_at,
            ) {
                merged.push(segment);
            }
        }

        // Non-type-condition segments must match.
        match (me.inner.get(me_idx), other.inner.get(other_idx)) {
            (Some(me_segment), Some(other_segment)) => {
                if me_segment != other_segment {
                    // Shapes differ here, so merging would be unsafe.
                    return me.clone();
                }

                merged.push(me_segment.clone());
                me_idx += 1;
                other_idx += 1;
                non_type_condition_position += 1;
            }
            // Both paths ended together.
            (None, None) => break,
            // One path ended earlier than the other.
            _ => return me.clone(),
        }
    }

    MergePath::new(merged)
}

/// More than one type condition in a row. It means "both", which merging them as a union would
/// get wrong, so such a step isn't batched.
fn has_stacked_type_conditions(path: &MergePath) -> bool {
    path.inner.windows(2).any(|pair| {
        matches!(
            pair,
            [Segment::TypeCondition(..), Segment::TypeCondition(..)]
        )
    })
}

impl FetchStepData {
    pub fn can_be_batched_with(&self, other: &Self, supergraph: &SupergraphState) -> bool {
        if !self.can_share_a_request(other) {
            return false;
        }

        // merged type branches still declare every variable, even when an entity's ancestor
        // only supplies one branch's context. keep non-null contexts in separate calls.
        if self
            .context_variable_definitions
            .iter()
            .chain(&other.context_variable_definitions)
            .any(|variable| matches!(variable.variable_type, TypeNode::NonNull(_)))
        {
            return false;
        }

        // Both steps must be the same fetch kind.
        if self.kind != other.kind {
            return false;
        }

        // Both steps must call the same service.
        if self.service_name != other.service_name {
            return false;
        }

        // Only entity fetches can be batched.
        if !self.is_entity_call() || !other.is_entity_call() {
            return false;
        }

        if !paths_batch(&self.response_path, &other.response_path) {
            return false;
        }

        if !self.inputs_hold_when_merged(other) {
            return false;
        }

        if has_stacked_type_conditions(&self.response_path)
            || has_stacked_type_conditions(&other.response_path)
        {
            return false;
        }

        if self.has_arguments_conflicts_with(other) {
            return false;
        }

        // Batched, both outputs go in one selection set per type, even though they come from
        // different places in the response. `thumbnail(width: 100)` under `Aquatics.photo` and
        // `thumbnail(width: 200)` under `Reptiles.photo` can't both be `Photo.thumbnail`.
        // `BatchFetch` can still send the two in one request.
        if self.output.response_keys_conflict_with(&other.output) {
            return false;
        }

        // Merged, every entity at either path gets the fields of both. `... on Product { a }`
        // under `ComponentA` and `... on Product { b }` under `ComponentB` would ask the
        // `ComponentA` products for `b` too, and the `ComponentB` ones for `a`.
        // Those stay apart, `BatchFetch` still sends them in one request, an alias each.
        // At the same path it's the same entities, so asking for both is fine.
        if self.response_path != other.response_path
            && outputs_differ_for_a_shared_type(&self.output, &other.output, supergraph)
        {
            return false;
        }

        let self_used_for_requires = self.flags.contains(FetchStepFlags::USED_FOR_REQUIRES);
        let other_used_for_requires = other.flags.contains(FetchStepFlags::USED_FOR_REQUIRES);
        // Mixing @requires and non-@requires steps can widen paths incorrectly.
        // Keep them separate to avoid regressions.
        if self_used_for_requires != other_used_for_requires {
            return false;
        }

        true
    }
}

/// Whether an object type gets other fields from `left` than from `right`.
/// Abstract types count for every object type they can be.
/// A type only one side asks for is fine. The paths differ at one type condition only, so
/// either that's the entity's own (`pet|[Cat]` and `pet|[Bird]`, the other side never reaches
/// it), or the rest of the path is the same and so are the types both sides end up at.
fn outputs_differ_for_a_shared_type(
    left: &FetchStepSelections,
    right: &FetchStepSelections,
    supergraph: &SupergraphState,
) -> bool {
    // both are sorted by type name
    if left.iter_selections().count() == right.iter_selections().count()
        && left.iter_selections().zip(right.iter_selections()).all(
            |((left_type, left), (right_type, right))| left_type == right_type && left == right,
        )
    {
        return false;
    }

    let overlap = |left_type: &str, right_type: &str| {
        left_type == right_type
            || match (
                supergraph.all_possible_types(left_type),
                supergraph.all_possible_types(right_type),
            ) {
                (Some(left), Some(right)) => !left.is_disjoint(right),
                (Some(left), None) => left.contains(right_type),
                (None, Some(right)) => right.contains(left_type),
                (None, None) => false,
            }
    };

    left.iter_selections().any(|(left_type, left_selections)| {
        right
            .iter_selections()
            .any(|(right_type, right_selections)| {
                overlap(left_type, right_type) && left_selections != right_selections
            })
    })
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use ahash::HashSet;

    use crate::query_planner::{
        ast::merge_path::{Condition, FieldPathSegment, MergePath, Segment},
        planner::plan_nodes::FlattenNodePath,
    };

    use super::merge_batched_response_paths;

    fn path(type_name: &str) -> MergePath {
        path_with_condition(&[type_name], None)
    }

    /// `products.@|[types] condition.reviews.@.product`
    fn path_with_condition(type_names: &[&str], condition: Option<Condition>) -> MergePath {
        MergePath::new(vec![
            Segment::Field(
                FieldPathSegment::named("products".to_string()).into(),
                0,
                None,
            ),
            Segment::List,
            Segment::TypeCondition(
                Rc::new(type_names.iter().map(|name| name.to_string()).collect()),
                condition,
            ),
            Segment::Field(
                FieldPathSegment::named("reviews".to_string()).into(),
                0,
                None,
            ),
            Segment::List,
            Segment::Field(
                FieldPathSegment::named("product".to_string()).into(),
                0,
                None,
            ),
        ])
    }

    /// Both calls are under `... on Book @include(if: $a)`, and so is the merged one.
    /// Without `$a`, it would run when `$a` is false too, without the keys only fetched under it.
    #[test]
    fn keeps_condition_of_type_condition() {
        let condition = Some(Condition::Include("a".to_string()));
        let me = path_with_condition(&["Book"], condition.clone());
        let other = path_with_condition(&["Book"], condition);

        let merged = merge_batched_response_paths(&me, &other, &|_| None);

        assert_eq!(merged, me);
    }

    /// `Book` and `User` are every type there, but the type condition has `@include(if: $a)`,
    /// so it stays.
    #[test]
    fn keeps_exhaustive_type_list_with_condition() {
        let condition = Some(Condition::Include("a".to_string()));
        let me = path_with_condition(&["Book"], condition.clone());
        let other = path_with_condition(&["User"], condition.clone());
        let possible_types = HashSet::from_iter(["Book".to_string(), "User".to_string()]);

        let merged = merge_batched_response_paths(&me, &other, &|position| {
            (position == 2).then_some(&possible_types)
        });

        assert_eq!(merged, path_with_condition(&["Book", "User"], condition));
    }

    #[test]
    fn keeps_non_exhaustive_type_list_in_flatten_path() {
        let me = path("Book");
        let other = path("User");
        let possible_types = HashSet::from_iter([
            "Book".to_string(),
            "User".to_string(),
            "Magazine".to_string(),
        ]);

        let merged = merge_batched_response_paths(&me, &other, &|position| {
            (position == 2).then_some(&possible_types)
        });

        assert_eq!(
            format!("{}", FlattenNodePath::from(merged)),
            "products.@|[Book|User].reviews.@.product"
        );
    }

    #[test]
    fn strips_type_list_when_type_conditions_are_exhaustive() {
        let me = path("Book");
        let other = path("User");
        let possible_types = HashSet::from_iter(["Book".to_string(), "User".to_string()]);

        let merged = merge_batched_response_paths(&me, &other, &|position| {
            (position == 2).then_some(&possible_types)
        });

        assert_eq!(
            format!("{}", FlattenNodePath::from(merged)),
            "products.@.reviews.@.product"
        );
    }
}
