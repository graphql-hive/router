use ahash::{HashMap, HashSet, HashSetExt};
use std::collections::VecDeque;
use std::hash::{Hash, Hasher};

use crate::query_planner::planner::plan_nodes::{FetchId, FetchNodePathSegment};

use petgraph::{graph::NodeIndex, visit::EdgeRef};
use tracing::{instrument, trace};

use crate::query_planner::{
    ast::{
        merge_path::{Condition, MergePath, Segment},
        selection_set::find_selection_set_by_path,
    },
    planner::fetch::{
        error::FetchGraphError,
        fetch_graph::FetchGraph,
        fetch_step_data::{FetchStepData, FetchStepFlags, FetchStepKind},
        response_keys::read_as_written,
    },
    state::supergraph_state::OperationKind,
};

/// Where merged-away steps went, kept for a whole pass. Passes queue steps and pick merge pairs
/// before merging, so a step they hold on to may be gone by the time they use it. A step merged
/// into one that got merged again later resolves to the last one, the one still in the graph.
#[derive(Default)]
pub(crate) struct MergedSteps(HashMap<NodeIndex, NodeIndex>);

impl MergedSteps {
    pub(crate) fn resolve(&self, mut step: NodeIndex) -> NodeIndex {
        while let Some(into) = self.0.get(&step) {
            step = *into;
        }
        step
    }

    pub(crate) fn record(&mut self, merged: NodeIndex, into: NodeIndex) {
        self.0.insert(merged, into);
    }
}

/// Handles the "target is non-entity, source has step-level condition" case.
/// When merging an entity fetch into a non-entity target, the condition must
/// stay attached to the source branch data, not to the whole target step.
fn merge_source_condition_into_non_entity_target(
    target: &FetchStepData,
    source: &mut FetchStepData,
    in_conditional_fragment: bool,
) -> Result<bool, FetchGraphError> {
    let Some(condition) = source.condition.clone() else {
        return Ok(false);
    };

    if target.is_entity_call() {
        return Ok(false);
    }

    // The source fetch step is an entity call, so it has both input and output.
    // The target fetch step is a regular (non-entity) query fetch.
    //
    // We can safely migrate source.input into source.output before merging:
    //
    // Input             -> Output
    // { id __typename } -> { price }
    //
    // becomes
    // { products { ... on Product @skip(if: $bool) { __typename id price } } }
    //
    // We do this only for non-entity target merges. Entity-to-entity merges use
    // different path/type rules and are handled in a separate branch.
    // The input is written the way a representation reads it (`id: _internal_qp_alias_0`),
    // so it goes in the way the fetch writes it (`_internal_qp_alias_0: id`).
    let mut input = source.input.clone();
    for (_, selection_set) in input.iter_selections_mut() {
        read_as_written(selection_set);
    }
    source.output.migrate(input, &MergePath::default(), None)?;

    // Check if the condition is already enforced by the path, or by the fragment the fields go in
    let condition_redundant = in_conditional_fragment
        || matches!(
            source.response_path.last(),
            Some(Segment::TypeCondition(_, Some(c)) | Segment::Field(_, _, Some(c))) if c == &condition
        );

    if !condition_redundant {
        source.output.wrap_with_condition(condition);
    }

    Ok(true)
}

#[instrument(level = "trace", skip_all)]
pub(crate) fn perform_fetch_step_merge(
    target_index: NodeIndex,
    source_index: NodeIndex,
    fetch_graph: &mut FetchGraph,
    force_merge_inputs: bool,
) -> Result<(), FetchGraphError> {
    let (target, source) = fetch_graph.get_pair_of_steps_mut(target_index, source_index)?;

    trace!(
        "merging fetch steps [{}] + [{}]",
        target_index.index(),
        source_index.index(),
    );

    // the merged call only keeps the gates both had, so before they go, see which ones each
    // side had on its own
    let (target_gates, source_gates): (Vec<_>, Vec<_>) =
        if target.is_entity_call() && source.is_entity_call() {
            (
                target.gates_not_shared_with(source).cloned().collect(),
                source.gates_not_shared_with(target).cloned().collect(),
            )
        } else {
            Default::default()
        };
    target.merge_context_metadata(source);

    // the merged call runs if either side does, but each side's input is only fetched under
    // that side's conditions, so remember it. a nested call we absorb doesn't count, it reads
    // our output, not our input
    let merges_input = force_merge_inputs || target.response_path == source.response_path;
    if target.is_entity_call()
        && source.is_entity_call()
        && merges_input
        && target.merge_adds_input_condition(source)
    {
        target.flags.insert(FetchStepFlags::CONDITIONAL_INPUT);
    }
    // A conditional source can sit below another one merged in before, whose fields are in
    // `... on T @include(if: $a)` now, while the source's path doesn't say so. It goes in there.
    let plain_path = source.response_path.slice_from(target.response_path.len());
    let source_fetch_path = match &source.condition {
        Some(condition) if !target.is_entity_call() => {
            target.output.path_under_condition(&plain_path, condition)
        }
        _ => plain_path.clone(),
    };
    let in_conditional_fragment = source_fetch_path != plain_path;
    let source_condition_merged =
        merge_source_condition_into_non_entity_target(target, source, in_conditional_fragment)?;
    if !source_condition_merged {
        target.scope_fetch_conditions_before_merge(source);
    }
    // A call counts on the step above for its outer gates: under `first @skip(if: $s) { .. }`
    // no `first` comes in when `$s` is true, so there's nothing to call for. Merged with a call
    // for the same objects that come in without `$s`, the objects are there anyway, so `$s`
    // goes on the call's own fields. Innermost first, so the outer gate ends up outside.
    for gate in target_gates.into_iter().rev() {
        target.output.wrap_with_condition(gate);
    }
    for gate in source_gates.into_iter().rev() {
        source.output.wrap_with_condition(gate);
    }

    // At the same spot both steps write the same object. If the target fetches one type and
    // the source another, the source's fields would land on the target's type: `Cat` fields
    // on `Animal`. `can_merge` keeps such steps apart, so getting here is a bug.
    if source_fetch_path.is_empty() {
        if let Some(target_type) = target.output.try_as_single() {
            if let Some((source_type, _)) = source
                .output
                .iter_selections()
                .find(|(source_type, _)| source_type.as_str() != target_type)
            {
                return Err(FetchGraphError::Internal(format!(
                    "can't merge the `{}` fields of step [{}] into the `{}` fields of step [{}]",
                    source_type,
                    source_index.index(),
                    target_type,
                    target_index.index(),
                )));
            }
        }
    }
    // a mutation's fields run in the order they're in, so at its root nothing moves ahead
    if source_fetch_path.is_empty() && target.operation_kind == OperationKind::Mutation {
        target.output.migrate_mutation_root(source.output.take())?;
    } else {
        target
            .output
            .migrate(source.output.take(), &source_fetch_path, None)?;
    }

    if let Some(input_rewrites) = source.input_rewrites.take() {
        if !input_rewrites.is_empty() {
            for input_rewrite in input_rewrites {
                target.add_input_rewrite(input_rewrite);
            }
        }
    }

    if force_merge_inputs {
        target
            .input
            .migrate(source.input.take(), &MergePath::default(), None)?;
    } else if target.input.selecting_same_types(&source.input) {
        // It's safe to not check if a condition was turned into an inline fragment,
        // because if a condition is present and "me" is a non-entity fetch step,
        // then the type_name values of the inputs are different.
        if target.response_path == source.response_path {
            target
                .input
                .migrate(source.input.take(), &MergePath::default(), None)?;
        } else if !source.response_path.starts_with(&target.response_path) {
            return Err(FetchGraphError::MismatchedResponsePath);
        }
        // Otherwise we pulled in a step from deeper in the response. Our own output
        // already has its input - that is why we could pull it in - so there is
        // nothing to copy over. See `can_absorb_nested_entity_call`.
    }

    // Conditions may have been pushed down to keep the merge correct.
    // If the merged fetch is still guarded by one shared condition, lift it back to
    // step level.
    if target.is_entity_call() {
        target.lift_shared_output_condition_to_fetch();
    }

    fetch_graph.replace_step(source_index, target_index);

    Ok(())
}

/// Checks if an ancestor node (`target_ancestor_index`) is reachable from a
/// child node (`child_index`) in a directed graph by following paths upwards
/// (traversing incoming edges), EXCLUDING any paths that start by traversing
/// the direct edge from the `target_ancestor_index` down to the `child_index`.
///
/// This is implemented as an iterative Breadth-First Search (BFS).
/// The search starts from all direct parents of `child_index` *except*
/// `target_ancestor_index`, and follows incoming edges from there.
pub fn is_reachable_via_alternative_upstream_path(
    graph: &FetchGraph,
    child_index: NodeIndex,
    target_ancestor_index: NodeIndex,
) -> Result<bool, FetchGraphError> {
    let mut queue: VecDeque<NodeIndex> = VecDeque::new();
    let mut visited: HashSet<NodeIndex> = HashSet::new();

    // Start BFS queue with all parents of `child_index` except `target_ancestor_index`
    for edge_ref in graph.parents_of(child_index) {
        let parent_index = edge_ref.source();

        if parent_index != target_ancestor_index {
            queue.push_back(parent_index);
            visited.insert(parent_index);
        }
    }

    if queue.is_empty() {
        return Ok(false);
    }

    // Perform BFS upwards (following incoming edges)
    while let Some(current_index) = queue.pop_front() {
        // If we reached the target ancestor indirectly
        if current_index == target_ancestor_index {
            return Ok(true);
        }

        // Explore further up the graph via the parents of the current node
        for edge_ref in graph.parents_of(current_index) {
            let parent_of_current_index = edge_ref.source();

            if visited.insert(parent_of_current_index) {
                queue.push_back(parent_of_current_index);
            }
        }
    }

    // no indirect path exists
    Ok(false)
}

impl FetchGraph {
    /// `into` takes `from`'s place: `from`'s children wait for it, `from`'s parents feed it, what
    /// read context from `from` reads it from `into`, and `from` goes. Children first, then
    /// parents.
    pub(crate) fn replace_step(&mut self, from: NodeIndex, into: NodeIndex) {
        let children: Vec<NodeIndex> = self.children_of(from).map(|edge| edge.target()).collect();
        let parents: Vec<NodeIndex> = self
            .parents_of(from)
            .map(|edge| edge.source())
            .filter(|&parent| parent != into)
            .collect();
        for child in children {
            self.connect(into, child);
        }
        for parent in parents {
            self.connect(parent, into);
        }
        let (from_id, into_id) = (self.graph[from].id, self.graph[into].id);
        self.replace_context_producer(from_id, into_id);
        self.remove_step(from);
    }

    /// Steps that got context from `from` get it from `to` now, as `from` was merged into it,
    /// or dropped for it. Only when `uses_context` says some step has producers.
    pub(crate) fn replace_context_producer(&mut self, from: FetchId, to: FetchId) {
        if !self.uses_context {
            return;
        }
        for step in self.graph.node_weights_mut() {
            if step.context_producers.remove(&from) {
                step.context_producers.insert(to);
            }
        }
    }
}

impl FetchGraph {
    pub(crate) fn merge_context_producers(&mut self) -> Result<(), FetchGraphError> {
        if !self.operation_kind.is_query() {
            return Ok(());
        }
        loop {
            let producer_ids: HashSet<_> = self
                .graph
                .node_weights()
                .flat_map(|step| step.context_producers.iter().copied())
                .collect();
            if producer_ids.is_empty() {
                return Ok(());
            }
            let mut candidate = None;
            // scan over all step pairs, index steps by service_name if planning time shows up
            for source_index in self.graph.node_indices() {
                let source = self.get_step_data(source_index)?;
                if !producer_ids.contains(&source.id) {
                    continue;
                }
                // dropping incoming edges below is only safe when there's a single upstream dependency
                if self.parents_of(source_index).count() != 1
                    || !source.is_entity_call()
                    || source.context_rewrites.is_some()
                    || source.input_rewrites.is_some()
                {
                    continue;
                }
                for target_index in self.graph.node_indices() {
                    if source_index == target_index {
                        continue;
                    }
                    let target = self.get_step_data(target_index)?;
                    // cheap checks first, the graph walk goes last
                    if target.service_name == source.service_name
                        && target.context_rewrites.is_none()
                        && target.can_absorb_nested_entity_call(source)
                        && !target.has_arguments_conflicts_with(source)
                        && self.is_descendant_of(source_index, target_index)
                    {
                        candidate = Some((target_index, source_index));
                        break;
                    }
                }
                if candidate.is_some() {
                    break;
                }
            }
            let Some((target, source)) = candidate else {
                break;
            };
            // the target already has every representation field, so the intervening fetches aren't prerequisites
            let edges: Vec<_> = self
                .graph
                .edges_directed(source, petgraph::Direction::Incoming)
                .map(|edge| edge.id())
                .collect();
            for edge in edges {
                self.graph.remove_edge(edge);
            }
            perform_fetch_step_merge(target, source, self, false)?;
        }
        Ok(())
    }
}

impl FetchStepData {
    fn field_levels_between(&self, other: &Self) -> usize {
        let field_count = |path: &MergePath| {
            path.inner
                .iter()
                .filter(|s| matches!(s, Segment::Field(..)))
                .count()
        };
        field_count(&other.response_path).saturating_sub(field_count(&self.response_path))
    }

    /// Whether two steps could become one request at all, what every merge checks first: they
    /// fetch for the same deferred part, so neither waits for the other's fields, and their
    /// `@fromContext` values don't clash.
    pub(crate) fn can_share_a_request(&self, other: &Self) -> bool {
        self.defer == other.defer
            && self
                .flags
                .contains(FetchStepFlags::CONNECTOR_LIST_ENTITY_SPLIT)
                == other
                    .flags
                    .contains(FetchStepFlags::CONNECTOR_LIST_ENTITY_SPLIT)
            && self.can_merge_context(other)
    }

    pub(crate) fn can_merge_context(&self, other: &Self) -> bool {
        if self.context_producers.contains(&other.id) || other.context_producers.contains(&self.id)
        {
            return false;
        }
        if self.context_rewrites.is_none() && other.context_rewrites.is_none() {
            return true;
        }
        if !self.is_entity_call() {
            return false;
        }
        let levels = self.field_levels_between(other);
        other.context_rewrites.as_ref().is_none_or(|rewrites| {
            rewrites.iter().all(|rewrite| {
                rewrite
                    .path
                    .iter()
                    .take_while(|s| matches!(s, FetchNodePathSegment::Parent))
                    .count()
                    >= levels
            })
        })
    }

    /// The gates we count on a step above for: not our own `condition` and not the ones on our
    /// path, the call has those itself.
    fn outer_gates(&self) -> impl Iterator<Item = &Condition> {
        self.gated_by.iter().filter(|&gate| {
            self.condition.as_ref() != Some(gate)
                && !self
                    .response_path
                    .conditions()
                    .any(|on_path| on_path == gate)
        })
    }

    /// Our outer gates that `other` doesn't have. The merged call doesn't count on them anymore.
    fn gates_not_shared_with<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = &'a Condition> {
        self.outer_gates()
            .filter(|gate| !other.gated_by.contains(gate))
    }

    pub(crate) fn merge_context_metadata(&mut self, other: &mut Self) {
        // the merged step runs for both, so only what both were planned under still holds
        self.gated_by
            .retain(|condition| other.gated_by.contains(condition));
        if let Some(mut rewrites) = other.context_rewrites.take() {
            let levels = self.field_levels_between(other);
            for rewrite in &mut rewrites {
                rewrite.path.drain(..levels);
            }
            // a variable both steps read, like the same field under `@include` and `@skip`,
            // is read once
            let ours = self.context_rewrites.get_or_insert_default();
            rewrites.retain(|rewrite| !ours.contains(rewrite));
            ours.extend(rewrites);
        }
        other.context_variable_definitions.retain(|theirs| {
            !self
                .context_variable_definitions
                .iter()
                .any(|ours| ours.name == theirs.name)
        });
        self.context_variable_definitions
            .append(&mut other.context_variable_definitions);
        self.context_producers.append(&mut other.context_producers);
    }

    pub fn can_merge(
        &self,
        self_index: NodeIndex,
        other_index: NodeIndex,
        other: &Self,
        fetch_graph: &FetchGraph,
    ) -> bool {
        if !self.can_share_a_request(other) {
            return false;
        }

        if self_index == other_index {
            return false;
        }

        if self.service_name != other.service_name {
            return false;
        }

        // Is `this` FetchStep the only one `other` waits for?
        let is_only_parent = (fetch_graph.parents_of(other_index).count() == 1
            && fetch_graph
                .parents_of(other_index)
                .all(|edge| edge.source() == self_index))
            || (other.context_rewrites.is_some()
                && fetch_graph
                    .parents_of(other_index)
                    .any(|edge| edge.source() == self_index)
                && fetch_graph.parents_of(other_index).all(|edge| {
                    edge.source() == self_index
                        || fetch_graph.is_descendant_of(self_index, edge.source())
                }));

        // A step-level condition skips the whole request, so entity calls under different
        // conditions stay apart. A root fetch takes a conditional entity call by putting its
        // fields under `... on T @include(if: $x)`.
        //
        // An unconditional entity call can do the same with a nested entity call only it feeds:
        // `listings { ... on Listing @include(if: $x) { pet } }`.
        //
        // See `issue_1308_conditional_rank_keeps_concrete_requires_types` test
        //
        // Two entity calls for the same objects can share a request when one of them has no
        // condition, as that request goes out anyway: `... on User @include(if: $x) { name }`.
        //
        // See `client_alias_named_like_a_key_field_under_a_condition` test
        if self.is_entity_call() && other.is_entity_call() && self.condition != other.condition {
            let absorbs_conditional_child = self.condition.is_none()
                && is_only_parent
                && self.can_absorb_nested_entity_call(other);
            let one_call_for_same_objects = self.response_path == other.response_path
                && (self.condition.is_none() || other.condition.is_none());
            if !absorbs_conditional_child && !one_call_for_same_objects {
                return false;
            }
        }

        // If both are entities, their response_paths should match,
        // as we can't merge entity calls resolving different entities.
        // The one exception is a nested entity call that we feed ourselves,
        // see `can_absorb_nested_entity_call`.
        if matches!(self.kind, FetchStepKind::Entity) && self.kind == other.kind {
            if self.response_path.eq(&other.response_path) {
                // Same objects, but their fields sit under other types: an `Animal` call next to
                // a `Cat | Dog` one. Merged, the `Cat` fields would end up on `Animal`.
                // Outputs, not inputs: an `@interfaceObject` call reads `User`s and writes
                // `NodeWithName`, like the plain `NodeWithName` call next to it.
                if !self.output.selecting_same_types(&other.output) {
                    return false;
                }
                if !self.inputs_hold_when_merged(other) {
                    return false;
                }
            } else if !(is_only_parent && self.can_absorb_nested_entity_call(other)) {
                return false;
            }
        } else {
            // otherwise we can merge
            if !other.response_path.starts_with(&self.response_path) {
                return false;
            }
        }

        if self.has_arguments_conflicts_with(other) {
            return false;
        }

        if is_only_parent {
            return true;
        }

        // if they do not share parents, they can't be merged
        if !fetch_graph.parents_of(self_index).all(|self_edge| {
            fetch_graph
                .parents_of(other_index)
                .any(|other_edge| other_edge.source() == self_edge.source())
        }) {
            return false;
        }

        true
    }

    /// Can the two calls share one call without losing input?
    ///
    /// A call's `@requires` fields are only fetched when its `@include`/`@skip` holds. If the
    /// merged call runs without them, the object goes out with a field missing, turns into
    /// `null`, and breaks the other side's fields too. So each side's input has to be there
    /// every time the merged call runs.
    pub(crate) fn inputs_hold_when_merged(&self, other: &Self) -> bool {
        !self.conditions_differ(other)
            || (self.input_present_when_merged_with(other)
                && other.input_present_when_merged_with(self))
    }

    /// Will the merged call have input that's only there sometimes?
    fn merge_adds_input_condition(&self, other: &Self) -> bool {
        if !self.conditions_differ(other) {
            return false;
        }
        if !self.is_unconditional() && !other.is_unconditional() {
            return true;
        }
        !self.inputs_hold_when_merged(other)
    }

    /// The two calls don't run under the same `@include`/`@skip`, on the call, its path, its
    /// input or the steps above it. An outer gate counts too: what was fetched for a call under
    /// `first @skip(if: $s)` isn't there when `$s` is true, even when the other call runs.
    fn conditions_differ(&self, other: &Self) -> bool {
        self.condition != other.condition
            || !self
                .response_path
                .conditions()
                .eq(other.response_path.conditions())
            || self.flags.contains(FetchStepFlags::CONDITIONAL_INPUT)
            || other.flags.contains(FetchStepFlags::CONDITIONAL_INPUT)
            || self.gates_not_shared_with(other).next().is_some()
            || other.gates_not_shared_with(self).next().is_some()
    }

    /// This call always runs and its input is always there.
    fn is_unconditional(&self) -> bool {
        self.condition.is_none()
            && self.response_path.conditions().next().is_none()
            && !self.flags.contains(FetchStepFlags::CONDITIONAL_INPUT)
            && self.outer_gates().next().is_none()
    }

    /// Is our input there every time the merged call runs? Yes if we always run. Otherwise
    /// `other` has to send each of our types too: at least our fields if it always runs, exactly
    /// our fields if it doesn't. A type only we send would go out even when we don't run, with
    /// fields missing.
    fn input_present_when_merged_with(&self, other: &Self) -> bool {
        if self.is_unconditional() {
            return true;
        }
        self.input.iter_selections().all(|(type_name, ours)| {
            let Some(theirs) = other.input.selections_for_definition(type_name) else {
                return false;
            };
            if other.is_unconditional() {
                theirs.contains(ours)
            } else {
                theirs.contains(ours) && ours.contains(theirs)
            }
        })
    }

    /// Only call this when we are the only step `other` waits for.
    /// If something else feeds it, the keys it sends may come from there,
    /// and pointing its other parents at us could change the order of the graph,
    /// or add a cycle.
    fn can_absorb_nested_entity_call(&self, other: &Self) -> bool {
        if !other.response_path.starts_with(&self.response_path) {
            return false;
        }

        let Some(input_type) = other.input.try_as_single() else {
            return false;
        };
        let Some(input_selections) = other.input.selections_for_definition(input_type) else {
            return false;
        };

        // The merge only knows where to put `other`'s fields when we fetch a single type.
        let Some(output_type) = self.output.try_as_single() else {
            return false;
        };

        // We must already have `other`'s input at that path.
        // If we do not, the fields we move here would have no object to sit in.
        let path = other.response_path.slice_from(self.response_path.len());
        self.output
            .selections_for_definition(output_type)
            .and_then(|output| find_selection_set_by_path(output, &path))
            .is_some_and(|at_path| at_path.contains(input_selections))
    }

    pub fn has_arguments_conflicts_with(&self, other: &Self) -> bool {
        // same-object outputs can use different context variables even when their
        // entity inputs match. keep those fetches apart so batching can put each
        // output under its own alias
        if self.response_path == other.response_path
            && self.output.response_keys_conflict_with(&other.output)
        {
            return true;
        }

        self.input.response_keys_conflict_with(&other.input)
    }
}

/// Hashes a response path to group steps by: its fields with their `@skip`/`@include`, their
/// arguments when `arguments`, and its type conditions when `type_conditions`. A grouping key
/// only, each pass checks the steps it puts together.
pub(super) fn hash_response_path(
    path: &MergePath,
    arguments: bool,
    type_conditions: bool,
    hasher: &mut impl Hasher,
) {
    for segment in path.inner.iter() {
        match segment {
            Segment::Field(field_name, arguments_hash, condition) => {
                0u8.hash(hasher);
                field_name.hash(hasher);
                if arguments {
                    arguments_hash.hash(hasher);
                }
                condition.hash(hasher);
            }
            Segment::List => 1u8.hash(hasher),
            Segment::TypeCondition(types, condition) => {
                if type_conditions {
                    2u8.hash(hasher);
                    for type_name in types.iter() {
                        type_name.hash(hasher);
                    }
                    condition.hash(hasher);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::query_planner::planner::plan_nodes::FetchId;
    use graphql_tools::parser::query::{Definition, OperationDefinition};

    use crate::query_planner::{
        ast::{
            merge_path::{FieldPathSegment, MergePath, Segment},
            selection_set::SelectionSet,
        },
        planner::fetch::{
            error::FetchGraphError,
            fetch_graph::FetchGraph,
            fetch_step_data::{FetchStepData, FetchStepFlags, FetchStepKind},
            selections::FetchStepSelections,
        },
        state::supergraph_state::{OperationKind, SubgraphName},
        utils::parsing::parse_operation,
    };

    use petgraph::graph::NodeIndex;

    use super::{perform_fetch_step_merge, MergedSteps};

    /// Selections for one or more types, e.g. `&[("User", "{ id }"), ("Admin", "{ id }")]`.
    fn selections(types: &[(&str, &str)]) -> FetchStepSelections {
        let parse = |query: &str| -> SelectionSet {
            match parse_operation(query).definitions.first() {
                Some(Definition::Operation(OperationDefinition::SelectionSet(s))) => {
                    s.clone().into()
                }
                _ => panic!("expected a selection set"),
            }
        };

        let mut result = FetchStepSelections::new_empty();
        for (type_name, query) in types {
            let mut single = FetchStepSelections::new(type_name);
            single.add(&parse(query)).unwrap();
            result.declare_known_type(type_name);
            result.migrate(single, &MergePath::default(), None).unwrap();
        }
        result
    }

    fn path(fields: &[&str]) -> MergePath {
        MergePath::new(
            fields
                .iter()
                .map(|name| match *name {
                    "@" => Segment::List,
                    name => {
                        Segment::Field(FieldPathSegment::named(name.to_string()).into(), 0, None)
                    }
                })
                .collect(),
        )
    }

    fn entity_step(
        service: &str,
        response_path: MergePath,
        input: FetchStepSelections,
        output: FetchStepSelections,
    ) -> FetchStepData {
        FetchStepData {
            id: FetchId(0),
            service_name: SubgraphName(service.to_string()),
            response_path,
            input,
            output,
            kind: FetchStepKind::Entity,
            operation_kind: OperationKind::Query,
            flags: FetchStepFlags::empty(),
            condition: None,
            gated_by: Vec::new(),
            defer: None,
            variable_usages: None,
            variable_definitions: None,
            mutation_field_position: None,
            input_rewrites: None,
            output_rewrites: None,
            context_rewrites: None,
            context_variable_definitions: Vec::new(),
            context_producers: Default::default(),
        }
    }

    #[test]
    fn contextual_merges_keep_values_upstream_and_rebase_parent_paths() {
        use crate::query_planner::{
            ast::operation::VariableDefinition,
            planner::plan_nodes::{FetchNodePathSegment, KeyRenamer},
            state::supergraph_state::TypeNode,
        };
        let mut graph = FetchGraph::new(OperationKind::Query).end_build();
        let mut producer = entity_step(
            "a",
            path(&["user"]),
            selections(&[("User", "{ id }")]),
            selections(&[("User", "{ currency }")]),
        );
        producer.id = FetchId(1);
        let producer = graph.add_step(producer);
        let mut parent = entity_step(
            "b",
            path(&["user"]),
            selections(&[("User", "{ id }")]),
            selections(&[("User", "{ tx { __typename id } }")]),
        );
        parent.id = FetchId(2);
        let parent = graph.add_step(parent);
        let mut consumer = entity_step(
            "b",
            path(&["user", "tx"]),
            selections(&[("Transaction", "{ __typename id }")]),
            selections(&[("Transaction", "{ amount }")]),
        );
        consumer.id = FetchId(3);
        consumer.context_producers.insert(FetchId(1));
        consumer.context_rewrites = Some(vec![KeyRenamer {
            path: vec![
                FetchNodePathSegment::Parent,
                FetchNodePathSegment::typename_equals_from_type("User".into()),
                FetchNodePathSegment::Key("currency".into()),
            ],
            rename_key_to: "__context_0".into(),
        }]);
        consumer
            .context_variable_definitions
            .push(VariableDefinition {
                name: "__context_0".into(),
                variable_type: TypeNode::Named("String".into()),
                default_value: None,
            });
        assert!(!graph
            .get_step_data(producer)
            .unwrap()
            .can_merge_context(&consumer));
        let mut root = graph.get_step_data(parent).unwrap().clone();
        root.kind = FetchStepKind::Root;
        assert!(!root.can_merge_context(&consumer));
        let mut too_high = graph.get_step_data(parent).unwrap().clone();
        too_high.response_path = MergePath::default();
        assert!(!too_high.can_merge_context(&consumer));
        let consumer = graph.add_step(consumer);
        graph.connect(producer, parent);
        graph.connect(producer, consumer);
        graph.connect(parent, consumer);
        assert!(graph.get_step_data(parent).unwrap().can_merge(
            parent,
            consumer,
            graph.get_step_data(consumer).unwrap(),
            &graph
        ));
        perform_fetch_step_merge(parent, consumer, &mut graph, false).unwrap();
        let merged = graph.get_step_data(parent).unwrap();
        assert_eq!(
            merged.context_rewrites.as_ref().unwrap()[0].path,
            vec![
                FetchNodePathSegment::typename_equals_from_type("User".into()),
                FetchNodePathSegment::Key("currency".into())
            ]
        );
        assert_eq!(merged.context_variable_definitions.len(), 1);
        assert_eq!(merged.context_producers, [FetchId(1)].into());
        let mut target = graph.get_step_data(producer).unwrap().clone();
        target.id = FetchId(4);
        let target = graph.add_step(target);
        perform_fetch_step_merge(target, producer, &mut graph, false).unwrap();
        assert_eq!(
            graph.get_step_data(parent).unwrap().context_producers,
            [FetchId(4)].into()
        );
    }

    /// A parent that fetches two types - what `batch_multi_type` builds - must not pull in a
    /// nested call. The merge only knows where to put the child's fields when the parent has a
    /// single type. Otherwise it looks for `Order` in the parent, and fails.
    #[test]
    fn multi_type_parent_does_not_absorb_nested_call() {
        let mut graph = FetchGraph::new(OperationKind::Query).end_build();

        let parent = graph.add_step(entity_step(
            "orders",
            path(&["accounts", "@"]),
            selections(&[
                ("User", "{ __typename id }"),
                ("Admin", "{ __typename id }"),
            ]),
            selections(&[
                ("User", "{ orders { __typename id } }"),
                ("Admin", "{ orders { __typename id } }"),
            ]),
        ));
        let child = graph.add_step(entity_step(
            "orders",
            path(&["accounts", "@", "orders", "@"]),
            selections(&[("Order", "{ __typename id }")]),
            selections(&[("Order", "{ sku }")]),
        ));
        graph.connect(parent, child);

        let parent_data = graph.get_step_data(parent).unwrap();
        let child_data = graph.get_step_data(child).unwrap();
        assert!(!parent_data.can_merge(parent, child, child_data, &graph));
    }

    /// Two entity calls for the same type at unrelated paths can't be merged. The merged step
    /// would only fetch at `a.@`, and the entities at `b.@` would be lost.
    #[test]
    fn same_type_entity_calls_at_unrelated_paths_do_not_merge() {
        let mut graph = FetchGraph::new(OperationKind::Query).end_build();

        let a = graph.add_step(entity_step(
            "catalog",
            path(&["a", "@"]),
            selections(&[("Order", "{ __typename id }")]),
            selections(&[("Order", "{ name }")]),
        ));
        let b = graph.add_step(entity_step(
            "catalog",
            path(&["b", "@"]),
            selections(&[("Order", "{ __typename id }")]),
            selections(&[("Order", "{ name }")]),
        ));

        let result = perform_fetch_step_merge(a, b, &mut graph, false);
        assert!(
            matches!(result, Err(FetchGraphError::MismatchedResponsePath)),
            "{result:?}"
        );
    }

    /// The `requires_requires` seed 4 order: 98 goes into 144, then 144 into 104. A pair that
    /// still names 98 has to land on 104, the one step left of the three.
    #[test]
    fn merged_steps_follow_the_whole_chain() {
        let [a, b, c, d] = [98, 144, 104, 3].map(NodeIndex::new);
        let mut merged = MergedSteps::default();
        merged.record(a, b);
        merged.record(b, c);

        assert_eq!(merged.resolve(a), c);
        assert_eq!(merged.resolve(b), c);
        assert_eq!(merged.resolve(c), c);
        assert_eq!(merged.resolve(d), d);
    }

    /// A child is a passthrough only when its input already has what it fetches for every
    /// type. Here it has the `User` fields but not the `Admin` ones.
    #[test]
    fn passthrough_needs_every_type_covered() {
        let mut graph = FetchGraph::new(OperationKind::Query).end_build();

        let parent = graph.add_step(entity_step(
            "accounts",
            path(&["accounts", "@"]),
            selections(&[("User", "{ __typename id }")]),
            selections(&[("User", "{ id }")]),
        ));
        let child = graph.add_step(entity_step(
            "accounts",
            path(&["accounts", "@"]),
            selections(&[
                ("User", "{ __typename id }"),
                ("Admin", "{ __typename id }"),
            ]),
            selections(&[("User", "{ id }"), ("Admin", "{ name }")]),
        ));
        graph.connect(parent, child);

        let parent_data = graph.get_step_data(parent).unwrap();
        let child_data = graph.get_step_data(child).unwrap();
        assert!(!parent_data.can_merge_passthrough_child(parent, child, child_data, &graph));
    }
}
