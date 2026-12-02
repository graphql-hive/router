//! Moving entity calls to a later wave so more of them share a request.
//!
//! A step runs in the first wave after its parents, but it can often run later without making
//! the plan longer: anything up to the wave before its earliest child, or the last wave. Entity
//! calls to the same subgraph in the same wave become one request, so for each subgraph we look
//! for calls whose windows meet and put them in the earliest wave they can all run in. A call
//! that would end up alone stays where it was, and so do calls that would share a request
//! anyway: moving them would only make them start later.
//!
//! With entity reuse on, a later call to a subgraph can copy what an earlier one already asked it
//! for, and skip the subgraph. Those two never go in one request, and the earlier one never
//! moves to where the later one runs: there'd be nothing to copy from yet.

use std::{cmp::Reverse, collections::BTreeSet, num::NonZeroU32};

use ahash::{HashMap, HashMapExt};
use petgraph::{
    algo::toposort,
    graph::NodeIndex,
    visit::{EdgeRef, NodeIndexable},
    Direction,
};

use crate::query_planner::{
    ast::{defer::DeferId, selection_set::SelectionSet},
    planner::{
        error::QueryPlanError,
        fetch::{fetch_graph::FetchGraph, fetch_step_data::FetchStepFlags},
        plan_nodes::{step_runs_when, RunsWhen},
    },
    state::supergraph_state::OperationKind,
    utils::cancellation::{CancelTick, CancellationError, CancellationToken},
};

use super::entity_reuse::{covers, key_mask, wanted, KeyMask};

/// The wave of every step, by index: the earliest one, or a later one where it joins other calls
/// to its subgraph.
pub(super) fn schedule_entity_batches(
    fetch_graph: &FetchGraph,
    root: NodeIndex,
    entity_reuse: bool,
    cancellation_token: &CancellationToken,
) -> Result<Vec<usize>, QueryPlanError> {
    let input = SchedulingInput::new(fetch_graph, root)?;
    let baseline = Schedule::new(&input);
    let schedule = greedy_batch_schedule(&input, &baseline, entity_reuse, cancellation_token)?;

    // a move also moves what waits for it, and that can take calls of other subgraphs out of
    // requests they shared. Those usually get merged again by later moves, but when the moves
    // don't save a request in the end, the plan is better off without any: they'd only make calls
    // start later.
    if input.batch_cost_estimate(&schedule) >= input.batch_cost_estimate(&baseline) {
        return Ok(baseline.earliest);
    }
    Ok(schedule.earliest)
}

const TICKS_PER_CLOCK_READ: NonZeroU32 = NonZeroU32::new(16).unwrap();

/// Moves calls, one subgraph at a time, to the waves where they share a request with other calls
/// to their subgraph. The result can make more requests than `baseline`, checking that is up to
/// the caller.
fn greedy_batch_schedule(
    input: &SchedulingInput<'_>,
    baseline: &Schedule,
    entity_reuse: bool,
    cancellation_token: &CancellationToken,
) -> Result<Schedule, CancellationError> {
    let order = batch_order(input, baseline);
    greedy_in_order(input, baseline, &order, entity_reuse, cancellation_token)
}

/// The subgraphs to batch, in the order they're looked at. Subgraphs whose calls have to run
/// first go first: a call that feeds another subgraph's call has an earlier deadline. Moving it
/// moves the calls that wait for it, and if those were merged and pinned already, it'd have no
/// room to move. Only calls that can move count: one stuck in its wave can't join a batch, so it
/// says nothing about which subgraph to look at first. With the same deadline, the subgraph with
/// the most calls first.
fn batch_order<'s>(input: &'s SchedulingInput<'_>, baseline: &Schedule) -> Vec<&'s Vec<NodeIndex>> {
    let mut subgraphs: Vec<&Vec<NodeIndex>> = input
        .movable_by_subgraph
        .iter()
        .filter(|steps| steps.len() > 1)
        .collect();
    subgraphs.sort_by_key(|steps| {
        let deadline = steps
            .iter()
            .filter(|&&step| baseline.latest(step) > baseline.earliest(step))
            .map(|&step| baseline.latest(step))
            .min()
            .unwrap_or(usize::MAX);
        (deadline, Reverse(steps.len()))
    });
    subgraphs
}

/// `greedy_batch_schedule`, the subgraphs looked at in `order`.
fn greedy_in_order(
    input: &SchedulingInput<'_>,
    baseline: &Schedule,
    order: &[&Vec<NodeIndex>],
    entity_reuse: bool,
    cancellation_token: &CancellationToken,
) -> Result<Schedule, CancellationError> {
    let mut reuse = ReuseIndex::new(input, entity_reuse);
    // ticks once per call looked at and once per candidate compared, so a scan of thousands of
    // calls still stops soon after the deadline. The clock is read every 16 ticks.
    let mut tick = cancellation_token.throttle_check(TICKS_PER_CLOCK_READ);
    let mut schedule = baseline.clone();
    for &steps in order {
        let mut candidates = BatchCandidates::new(steps, &reuse, &schedule);
        while let Some(batch_move) = candidates.next_move(&schedule, &mut reuse, &mut tick)? {
            schedule.apply_move(input, &batch_move);
            candidates.refresh(&schedule);
        }
    }
    Ok(schedule)
}

/// The steps of a fetch graph, and the entity calls that can move.
struct SchedulingInput<'a> {
    graph: &'a FetchGraph,
    root: NodeIndex,
    /// every step but the root, parents first
    topological_order: Vec<NodeIndex>,
    /// the calls that can move, per subgraph and `@defer` part, in `topological_order`. Calls of
    /// different parts never share a request, so a move across parts would only delay one. See
    /// `greedy_batch_schedule` for the order the groups are looked at in.
    movable_by_subgraph: Vec<Vec<NodeIndex>>,
    /// by step index, when the step runs, one class per different `RunsWhen`, `NEVER` for a
    /// step that never runs
    class_of: Vec<usize>,
    /// per class, the classes whose steps run whenever its steps do, itself included
    implied: Vec<Vec<usize>>,
}

/// The class of a step that never runs, see `SchedulingInput::class_of`.
const NEVER: usize = usize::MAX;

impl<'a> SchedulingInput<'a> {
    fn new(graph: &'a FetchGraph, root: NodeIndex) -> Result<Self, QueryPlanError> {
        let topological_order: Vec<NodeIndex> = toposort(&graph.graph, None)
            .map_err(|_| QueryPlanError::Internal("the fetch graph has a cycle".to_string()))?
            .into_iter()
            .filter(|&index| index != root)
            .collect();
        // only entity calls of a query move: mutations keep their order, root fetches don't batch
        let movable = |index: NodeIndex| {
            let step = &graph.graph[index];
            graph.operation_kind == OperationKind::Query
                && step.is_entity_call()
                && !step
                    .flags
                    .contains(FetchStepFlags::CONNECTOR_LIST_ENTITY_SPLIT)
                && step.context_producers.is_empty()
                && step.context_rewrites.is_none()
        };
        // calls to one subgraph for one part
        type Group<'a> = (&'a str, Option<DeferId>);
        let mut movable_by_subgraph: Vec<(Group, Vec<NodeIndex>)> = Vec::new();
        for index in topological_order
            .iter()
            .copied()
            .filter(|&index| movable(index))
        {
            let step = &graph.graph[index];
            let key = (step.service_name.0.as_str(), step.defer);
            match movable_by_subgraph
                .iter_mut()
                .find(|(group, _)| *group == key)
            {
                Some((_, steps)) => steps.push(index),
                None => movable_by_subgraph.push((key, vec![index])),
            }
        }
        movable_by_subgraph.sort_by_key(|(_, steps)| Reverse(steps.len()));
        // nearly every plan has one class, the steps that always run, and a few more
        let mut classes: HashMap<RunsWhen, usize> = HashMap::new();
        let mut class_of = vec![NEVER; graph.graph.node_bound()];
        for &index in &topological_order {
            let runs_when = step_runs_when(&graph.graph[index]);
            if runs_when != RunsWhen::Never {
                let next = classes.len();
                class_of[index.index()] = *classes.entry(runs_when).or_insert(next);
            }
        }
        let mut by_class: Vec<&RunsWhen> = vec![&RunsWhen::Never; classes.len()];
        for (runs_when, &class) in &classes {
            by_class[class] = runs_when;
        }
        let implied = by_class
            .iter()
            .map(|when| {
                (0..by_class.len())
                    .filter(|&then| when.implies(by_class[then]))
                    .collect()
            })
            .collect();
        Ok(Self {
            graph,
            root,
            topological_order,
            class_of,
            implied,
            movable_by_subgraph: movable_by_subgraph
                .into_iter()
                .map(|(_, steps)| steps)
                .collect(),
        })
    }

    fn bound(&self) -> usize {
        self.graph.graph.node_bound()
    }

    /// Roughly the requests the calls make: one per subgraph and wave it has calls in. It's not
    /// exact, a batch with too many aliases gets split later on.
    fn batch_cost_estimate(&self, schedule: &Schedule) -> usize {
        self.movable_by_subgraph
            .iter()
            .map(|steps| {
                let waves: BTreeSet<usize> =
                    steps.iter().map(|&step| schedule.earliest(step)).collect();
                waves.len()
            })
            .sum()
    }
}

/// When each step runs: in the first wave it can, unless it's pinned to a later one. Also the
/// last wave it could run in without making the plan longer. All by step index.
#[derive(Clone)]
struct Schedule {
    pinned: Vec<Option<usize>>,
    earliest: Vec<usize>,
    latest: Vec<usize>,
}

impl Schedule {
    fn new(input: &SchedulingInput) -> Self {
        let mut schedule = Self {
            pinned: vec![None; input.bound()],
            earliest: Vec::new(),
            latest: Vec::new(),
        };
        schedule.recompute_windows(input);
        schedule
    }

    fn earliest(&self, step: NodeIndex) -> usize {
        self.earliest[step.index()]
    }

    fn latest(&self, step: NodeIndex) -> usize {
        self.latest[step.index()]
    }

    fn apply_move(&mut self, input: &SchedulingInput, batch_move: &BatchMove) {
        for step in &batch_move.steps {
            self.pinned[step.index()] = Some(batch_move.wave);
        }
        self.recompute_windows(input);
    }

    fn recompute_windows(&mut self, input: &SchedulingInput) {
        let graph = &input.graph.graph;
        self.earliest = vec![0; input.bound()];
        for &index in &input.topological_order {
            let after_parents = graph
                .edges_directed(index, Direction::Incoming)
                .filter(|edge| edge.source() != input.root)
                .map(|edge| self.earliest(edge.source()) + 1)
                .max()
                .unwrap_or(0);
            self.earliest[index.index()] =
                self.pinned[index.index()].unwrap_or(0).max(after_parents);
        }
        // A step can go as late as the last wave of the steps that run whenever it does. A wave
        // only a step under `@include`/`@skip` runs in may not be there, and moving a call into it
        // would make the plan longer when it isn't: `x` waiting in wave 3 for `y @include(if: $c)`
        // makes it 3 waves long with `$c` off too.
        let mut class_last = vec![0; input.implied.len()];
        for &index in &input.topological_order {
            if let Some(last) = class_last.get_mut(input.class_of[index.index()]) {
                *last = (*last).max(self.earliest(index));
            }
        }
        let reach: Vec<usize> = input
            .implied
            .iter()
            .map(|then| {
                then.iter()
                    .map(|&class| class_last[class])
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        let last = class_last.iter().copied().max().unwrap_or(0);
        self.latest = vec![last; input.bound()];
        for &index in input.topological_order.iter().rev() {
            let own = reach
                .get(input.class_of[index.index()])
                .map_or(0, |&reach| reach)
                .max(self.earliest(index));
            let before_children = graph
                .edges_directed(index, Direction::Outgoing)
                .map(|edge| self.latest(edge.target()).saturating_sub(1))
                .min()
                .unwrap_or(own)
                .min(own);
            self.latest[index.index()] = self.pinned[index.index()]
                .unwrap_or(before_children)
                .min(before_children);
        }
    }
}

/// Calls to move to one wave, where they share a request.
struct BatchMove {
    steps: Vec<NodeIndex>,
    wave: usize,
}

/// A group of calls asking for the same thing.
type SelectionGroupId = usize;

/// With entity reuse on, `b` may copy from `a` instead of asking the subgraph: they're calls to
/// the same subgraph for the same type, and `a` asks for all `b` needs. Then `a` has to run
/// before `b`, in one request there's nothing to copy from yet. It's the same test entity reuse
/// uses to wait for an earlier call to the same subgraph.
///
/// There are many calls but few different selections, so calls asking for the same thing share
/// a `SelectionGroupId`, and whether one covers another is worked out once, for the pairs that
/// come up.
struct ReuseIndex<'a> {
    selections: Vec<(&'a str, &'a SelectionSet)>,
    /// by selection group, the response keys it asks for, `__typename` left out like `covers`
    /// does
    keys: Vec<KeyMask>,
    /// by step index, `None` for a call that can't copy, or with entity reuse off
    group_of_step: Vec<Option<SelectionGroupId>>,
    covers: HashMap<(SelectionGroupId, SelectionGroupId), bool>,
}

impl<'a> ReuseIndex<'a> {
    fn new(input: &SchedulingInput<'a>, entity_reuse: bool) -> Self {
        let mut reuse = Self {
            selections: Vec::new(),
            keys: Vec::new(),
            group_of_step: vec![None; input.bound()],
            covers: HashMap::new(),
        };
        if !entity_reuse {
            return reuse;
        }
        let mut ids: HashMap<(&str, &SelectionSet), SelectionGroupId> = HashMap::new();
        for &step in input.movable_by_subgraph.iter().flatten() {
            let Some(selection) = wanted(&input.graph.graph[step]) else {
                continue;
            };
            let id = *ids.entry(selection).or_insert_with(|| {
                reuse.selections.push(selection);
                reuse
                    .keys
                    .push(key_mask(selection.1, |field| field.name != "__typename"));
                reuse.selections.len() - 1
            });
            reuse.group_of_step[step.index()] = Some(id);
        }
        reuse
    }

    /// Could a call asking for `copier` copy from one asking for `source`?
    fn covers(&mut self, source: SelectionGroupId, copier: SelectionGroupId) -> bool {
        // a source has every response key of what it covers, so most pairs end here, without
        // comparing the selections or keeping the answer
        if !self.keys[source].has_all(self.keys[copier]) {
            return false;
        }
        let selections = &self.selections;
        *self.covers.entry((source, copier)).or_insert_with(|| {
            let ((source_type, source_fields), (copier_type, copier_fields)) =
                (selections[source], selections[copier]);
            source_type == copier_type && covers(source_fields, copier_fields)
        })
    }

    /// Calls of these groups never share a request. A selection covers itself, so calls of the
    /// same group never do either.
    fn conflict(&mut self, a: SelectionGroupId, b: SelectionGroupId) -> bool {
        self.covers(a, b) || self.covers(b, a)
    }
}

/// An entity call that could move. Calls are ordered by `subgraph_order`, their place in their
/// subgraph's calls, which come in plan order: node indexes don't follow it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Candidate {
    subgraph_order: usize,
    step: NodeIndex,
    group: Option<SelectionGroupId>,
}

/// One subgraph's calls, swept by deadline: the last wave each can run in. A call is consumed
/// once it's been looked at, whether it moved or not.
struct BatchCandidates {
    all: Vec<Candidate>,
    /// by subgraph order
    consumed: Vec<bool>,
    /// the calls left, the one that has to run first at the end
    by_latest: Vec<Candidate>,
    /// the calls that aren't ready yet, the one that can run first at the end
    not_ready: Vec<Candidate>,
    /// the ready calls that can't copy, and the ones that can, by selection group
    ready: BTreeSet<Candidate>,
    ready_by_group: HashMap<SelectionGroupId, BTreeSet<Candidate>>,
    /// per selection group, the waves its calls run in, sorted
    group_waves: HashMap<SelectionGroupId, Vec<usize>>,
}

impl BatchCandidates {
    fn new(steps: &[NodeIndex], reuse: &ReuseIndex, schedule: &Schedule) -> Self {
        let all = steps
            .iter()
            .enumerate()
            .map(|(subgraph_order, &step)| Candidate {
                subgraph_order,
                step,
                group: reuse.group_of_step[step.index()],
            })
            .collect();
        let mut candidates = Self {
            all,
            consumed: vec![false; steps.len()],
            by_latest: Vec::new(),
            not_ready: Vec::new(),
            ready: BTreeSet::new(),
            ready_by_group: HashMap::new(),
            group_waves: HashMap::new(),
        };
        candidates.refresh(schedule);
        candidates
    }

    /// Starts over with the calls left, for when the schedule changed.
    fn refresh(&mut self, schedule: &Schedule) {
        self.by_latest = self
            .all
            .iter()
            .copied()
            .filter(|call| !self.consumed[call.subgraph_order])
            .collect();
        self.by_latest
            .sort_by_key(|call| Reverse((schedule.latest(call.step), call.step.index())));
        self.not_ready.clone_from(&self.by_latest);
        self.not_ready
            .sort_by_key(|call| Reverse(schedule.earliest(call.step)));
        self.ready.clear();
        self.ready_by_group.clear();

        self.group_waves.clear();
        for call in &self.all {
            if let Some(group) = call.group {
                let waves = self.group_waves.entry(group).or_default();
                waves.push(schedule.earliest(call.step));
            }
        }
        for waves in self.group_waves.values_mut() {
            waves.sort_unstable();
        }
    }

    /// The next calls to move: the call left with the earliest deadline, and the ready calls that
    /// can share a request with it, moved to the earliest wave they can all run in. Calls that
    /// would run alone, or share a request anyway, stay where they are.
    fn next_move(
        &mut self,
        schedule: &Schedule,
        reuse: &mut ReuseIndex,
        tick: &mut CancelTick,
    ) -> Result<Option<BatchMove>, CancellationError> {
        let earliest = |call: &Candidate| schedule.earliest(call.step);
        // the earliest wave all of `calls` can run in
        let earliest_shared = |calls: &[Candidate]| calls.iter().map(earliest).fold(0, usize::max);
        while let Some(first) = self.next_by_deadline() {
            tick.bail_if_cancelled()?;
            // calls are taken by deadline, so every call left has a deadline at `deadline` or
            // later. Whether one can run in that wave only depends on its earliest wave then.
            let deadline = schedule.latest(first.step);
            self.advance_to_deadline(deadline, schedule);
            let mut compatible = self.compatible_candidates(first, reuse, tick)?;
            self.consume(first);
            if compatible.len() < 2 {
                continue;
            }

            let proposed_wave = earliest_shared(&compatible);
            // a call another one could copy from mustn't move to or past where that one runs
            compatible.retain(|call| {
                earliest(call) >= proposed_wave
                    || !self.has_copier_between(call, earliest(call), proposed_wave, reuse)
            });
            for &call in &compatible {
                self.consume(call);
            }
            if compatible.len() < 2 {
                continue;
            }
            let target_wave = earliest_shared(&compatible);
            // nothing to gain when they'd all run in that wave anyway
            if compatible.iter().all(|call| earliest(call) == target_wave) {
                continue;
            }
            return Ok(Some(BatchMove {
                steps: compatible.iter().map(|call| call.step).collect(),
                wave: target_wave,
            }));
        }
        Ok(None)
    }

    /// The call left with the earliest deadline.
    fn next_by_deadline(&mut self) -> Option<Candidate> {
        while let Some(&call) = self.by_latest.last() {
            if !self.consumed[call.subgraph_order] {
                return Some(call);
            }
            self.by_latest.pop();
        }
        None
    }

    /// Makes ready the calls that can run by `wave`.
    fn advance_to_deadline(&mut self, wave: usize, schedule: &Schedule) {
        while let Some(&call) = self.not_ready.last() {
            if schedule.earliest(call.step) > wave {
                break;
            }
            self.not_ready.pop();
            if !self.consumed[call.subgraph_order] {
                self.ready_set(call).insert(call);
            }
        }
    }

    /// `first` and the ready calls that can go in one request with it, in plan order. Never a
    /// call and one that could copy from it. Calls of one selection group conflict, so only the
    /// first ready call of each group has a chance.
    fn compatible_candidates(
        &self,
        first: Candidate,
        reuse: &mut ReuseIndex,
        tick: &mut CancelTick,
    ) -> Result<Vec<Candidate>, CancellationError> {
        let heads = self
            .ready_by_group
            .values()
            .filter_map(|calls| calls.first());
        let mut candidates: Vec<Candidate> = self.ready.iter().chain(heads).copied().collect();
        candidates.sort_unstable();

        let mut compatible = vec![first];
        let mut joined: Vec<SelectionGroupId> = first.group.into_iter().collect();
        for call in candidates.into_iter().filter(|&call| call != first) {
            tick.bail_if_cancelled()?;
            if let Some(group) = call.group {
                if joined.iter().any(|&other| reuse.conflict(group, other)) {
                    continue;
                }
                joined.push(group);
            }
            compatible.push(call);
        }
        Ok(compatible)
    }

    /// Does a call that could copy from `call` run after `from` and by `to`? Moving `call` from
    /// wave `from` to `to` would take its entities away from such a call. One that runs by
    /// `from` couldn't copy from it anyway, and that includes `call` itself.
    fn has_copier_between(
        &self,
        call: &Candidate,
        from: usize,
        to: usize,
        reuse: &mut ReuseIndex,
    ) -> bool {
        let Some(group) = call.group else {
            return false;
        };
        self.group_waves.iter().any(|(&other, waves)| {
            let after_from = waves.partition_point(|&wave| wave <= from);
            waves.get(after_from).is_some_and(|&wave| wave <= to) && reuse.covers(group, other)
        })
    }

    fn consume(&mut self, call: Candidate) {
        self.consumed[call.subgraph_order] = true;
        self.ready_set(call).remove(&call);
    }

    /// Where `call` is kept while it's ready.
    fn ready_set(&mut self, call: Candidate) -> &mut BTreeSet<Candidate> {
        match call.group {
            Some(group) => self.ready_by_group.entry(group).or_default(),
            None => &mut self.ready,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashMap};

    use petgraph::graph::NodeIndex;

    use crate::query_planner::{
        ast::{
            merge_path::MergePath,
            selection_item::SelectionItem,
            selection_set::{FieldSelection, SelectionSet},
        },
        planner::fetch::{
            fetch_graph::FetchGraph,
            fetch_step_data::{FetchStepData, FetchStepFlags, FetchStepKind},
            selections::FetchStepSelections,
        },
        state::supergraph_state::{OperationKind, SubgraphName},
    };

    use super::{
        greedy_batch_schedule, schedule_entity_batches, CancellationError, CancellationToken,
        DeferId, QueryPlanError, Schedule, SchedulingInput,
    };

    /// Builds a fetch graph from named entity calls.
    ///
    /// One call per line: `name {fields} after parent, parent`. The subgraph is the name without
    /// its number, so `a1` and `a2` are calls to `a`. Every call is for type `T`, the fields are
    /// what it asks for, used with entity reuse. A call without `after` runs right after the root.
    /// A name ending in `*`, like `a2*`, is a call of a `@defer` part.
    fn call_graph(
        calls: &str,
        operation_kind: OperationKind,
    ) -> (FetchGraph, NodeIndex, Vec<Call<'_>>) {
        let mut graph = FetchGraph::new(operation_kind);
        let root = add_step(&mut graph, "root", FetchStepKind::Root, &[]);
        let mut calls_in_order = Vec::new();
        let mut steps: HashMap<&str, NodeIndex> = HashMap::new();
        for line in calls.lines().map(str::trim).filter(|line| !line.is_empty()) {
            let (call, after) = match line.split_once(" after ") {
                Some((call, parents)) => (call, parents.split(", ").collect()),
                None => (line, Vec::new()),
            };
            let (name, fields) = match call.split_once(" {") {
                Some((name, fields)) => (
                    name,
                    fields.trim_end_matches('}').split_whitespace().collect(),
                ),
                None => (call, Vec::new()),
            };
            let deferred = name.ends_with('*');
            let subgraph = name
                .trim_end_matches('*')
                .trim_end_matches(|c: char| c.is_ascii_digit());
            let step = add_step(&mut graph, subgraph, FetchStepKind::Entity, &fields);
            if deferred {
                graph.graph[step].defer = Some(DeferId::try_from(1).unwrap());
            }
            if after.is_empty() {
                graph.connect(root, step);
            }
            for parent in &after {
                graph.connect(steps[parent], step);
            }
            calls_in_order.push(Call {
                name,
                subgraph,
                step,
                after,
            });
            steps.insert(name, step);
        }
        graph.root_index = Some(root);
        (graph.end_build(), root, calls_in_order)
    }

    struct Call<'a> {
        name: &'a str,
        subgraph: &'a str,
        step: NodeIndex,
        after: Vec<&'a str>,
    }

    /// One line per request, in the order they can start: the calls to one subgraph in one wave,
    /// and the calls it waits for, the parents of all of them.
    fn format_requests(calls: &[Call], waves: &[usize]) -> String {
        struct Request<'a> {
            wave: usize,
            subgraph: &'a str,
            calls: Vec<&'a str>,
            after: Vec<&'a str>,
        }
        let mut requests: Vec<Request> = Vec::new();
        for call in calls {
            let wave = waves[call.step.index()];
            let index = match requests
                .iter()
                .position(|request| request.wave == wave && request.subgraph == call.subgraph)
            {
                Some(index) => index,
                None => {
                    requests.push(Request {
                        wave,
                        subgraph: call.subgraph,
                        calls: Vec::new(),
                        after: Vec::new(),
                    });
                    requests.len() - 1
                }
            };
            let request = &mut requests[index];
            request.calls.push(call.name);
            for parent in &call.after {
                if !request.after.contains(parent) {
                    request.after.push(parent);
                }
            }
        }
        requests.sort_by_key(|request| request.wave);
        let names: Vec<String> = requests
            .iter()
            .map(|request| request.calls.join(" "))
            .collect();
        let width = names.iter().map(String::len).max().unwrap_or(0);
        requests
            .iter()
            .zip(names)
            .map(|(request, names)| match request.after.is_empty() {
                true => names,
                false => format!("{names:width$}   after {}", request.after.join(" ")),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Schedules the calls of a query and shows the requests they end up in.
    fn schedule(calls: &str, entity_reuse: bool) -> String {
        schedule_operation(calls, OperationKind::Query, entity_reuse)
    }

    fn schedule_operation(
        calls: &str,
        operation_kind: OperationKind,
        entity_reuse: bool,
    ) -> String {
        let (graph, root, calls) = call_graph(calls, operation_kind);
        let waves =
            schedule_entity_batches(&graph, root, entity_reuse, &CancellationToken::new()).unwrap();
        format_requests(&calls, &waves)
    }

    /// For calls whose moves get dropped, with entity reuse off: the requests after the moves,
    /// and the requests the calls end up in, each with how many it estimates. Checks the moves did
    /// change the waves, and the calls ended up back in the waves they started in.
    fn fallback_schedules(calls: &str) -> (String, String) {
        let (graph, root, calls) = call_graph(calls, OperationKind::Query);
        let input = SchedulingInput::new(&graph, root).unwrap();
        let baseline = Schedule::new(&input);
        let moved =
            greedy_batch_schedule(&input, &baseline, false, &CancellationToken::new()).unwrap();
        assert_ne!(moved.earliest, baseline.earliest);
        let result =
            schedule_entity_batches(&graph, root, false, &CancellationToken::new()).unwrap();
        assert_eq!(result, baseline.earliest);

        let show = |schedule: &Schedule| {
            format!(
                "requests: {}\n{}",
                input.batch_cost_estimate(schedule),
                format_requests(&calls, &schedule.earliest)
            )
        };
        (show(&moved), show(&baseline))
    }

    fn add_step(
        graph: &mut FetchGraph,
        subgraph: &str,
        kind: FetchStepKind,
        fields: &[&str],
    ) -> NodeIndex {
        let mut output = FetchStepSelections::new("T");
        // a call asks for something, a step that asks for nothing never runs
        let fields = if fields.is_empty() {
            &["__typename"][..]
        } else {
            fields
        };
        let asked = SelectionSet {
            items: fields
                .iter()
                .map(|&name| {
                    SelectionItem::Field(FieldSelection {
                        name: name.to_string(),
                        ..FieldSelection::new_typename()
                    })
                })
                .collect(),
        };
        output.add(&asked).unwrap();
        let operation_kind = graph.operation_kind.clone();
        let id = graph.create_fetch_id();
        graph.add_step(FetchStepData {
            id,
            service_name: SubgraphName(subgraph.to_string()),
            response_path: MergePath::default(),
            input: FetchStepSelections::new("T"),
            output,
            kind,
            operation_kind,
            flags: FetchStepFlags::empty(),
            condition: None,
            gated_by: Vec::new(),
            variable_usages: None,
            variable_definitions: None,
            mutation_field_position: None,
            input_rewrites: None,
            output_rewrites: None,
            context_rewrites: None,
            context_variable_definitions: Vec::new(),
            context_producers: BTreeSet::new(),
            defer: None,
        })
    }

    /// `c1` joins `c2` in wave 1 to save a `c` request. When `c2` is in a `@defer` part, the two
    /// never share a request, so `c1` stays where it is.
    #[test]
    fn calls_of_different_defer_parts_dont_move_together() {
        insta::assert_snapshot!(schedule("c1\nx\nc2 after x", false), @r"
        x
        c1 c2   after x
        ");
        insta::assert_snapshot!(schedule("c1\nx\nc2* after x", false), @r"
        c1
        x
        c2*   after x
        ");
    }

    /// Without moves it's 6 requests: `c` in waves 0 and 1, `a` and `b` in wave 1,
    /// `x` in wave 0, and `d` in wave 2.
    ///
    /// `c1` feeds `a1` and `b1`, so `c` is looked at first. `c1` joins `c2` in wave 1, one `c`
    /// request less. `a1` and `b1` wait for `c1`, so they go to wave 2, away from the rest of their
    /// batches. `b` gets its batch back there, `a` can't: `d` waits for `a2`. 6 requests is no
    /// better than 6, and the moves would only make calls start later, so they're dropped.
    #[test]
    fn falls_back_when_batch_cost_doesnt_drop() {
        let calls = "
            c1
            x
            a1 after c1
            a2 after x
            a3 after x
            b1 after c1
            b2 after x
            b3 after x
            c2 after x
            d after a2
        ";
        let (moved, result) = fallback_schedules(calls);
        insta::assert_snapshot!(moved, @r"
        requests: 6
        x
        c1 c2      after x
        a2 a3      after x
        a1         after c1
        b1 b2 b3   after c1 x
        d          after a2
        ");
        insta::assert_snapshot!(result, @r"
        requests: 6
        c1
        x
        a1 a2 a3   after c1 x
        b1 b2 b3   after c1 x
        c2         after x
        d          after a2
        ");
    }

    /// The same, but `a2` and `b2` have to stay in wave 1, `d1` and `d2` wait for them, so `a1`
    /// and `b1` can't get their batches back in wave 2. The moves cost 7 requests instead of 6.
    #[test]
    fn falls_back_when_batch_cost_increases() {
        let calls = "
            c1
            x
            a1 after c1
            a2 after x
            a3 after x
            b1 after c1
            b2 after x
            b3 after x
            c2 after x
            c3 after x
            c4 after x
            d1 after a2
            d2 after b2
        ";
        let (moved, result) = fallback_schedules(calls);
        insta::assert_snapshot!(moved, @r"
        requests: 7
        x
        c1 c2 c3 c4   after x
        a2 a3         after x
        b2 b3         after x
        a1            after c1
        b1            after c1
        d1 d2         after a2 b2
        ");
        insta::assert_snapshot!(result, @r"
        requests: 6
        c1
        x
        a1 a2 a3   after c1 x
        b1 b2 b3   after c1 x
        c2 c3 c4   after x
        d1 d2      after a2 b2
        ");
    }

    /// Without moves it's 5 requests: `c` in waves 0 and 1, `a` in wave 1, `x` in wave 0,
    /// and `d` in wave 2.
    ///
    /// `c1` could join `c2` in wave 1, one `c` request less. But `a1` waits for `c1`, so it'd go
    /// to wave 2, away from `a2` and `a3`: an `a` request more. Still 5 requests, and `c1` and
    /// `a1` would start later, so the moves are dropped.
    #[test]
    fn keeps_the_waves_when_moves_save_no_request() {
        let calls = "
            c1
            x
            a1 after c1
            a2 after x
            a3 after x
            c2 after x
            d after a2
        ";
        let (moved, result) = fallback_schedules(calls);
        insta::assert_snapshot!(moved, @r"
        requests: 5
        x
        c1 c2   after x
        a2 a3   after x
        a1      after c1
        d       after a2
        ");
        insta::assert_snapshot!(result, @r"
        requests: 5
        c1
        x
        a1 a2 a3   after c1 x
        c2         after x
        d          after a2
        ");
    }

    /// `c0` can't move, `d0` and `d1` wait for it in the waves right after it, so it can't join
    /// a batch and doesn't make `c` go first. `d` goes first: `d2` joins `d0` in wave 1, `c2` waits
    /// for `d2` so it goes to wave 2, and `c1` follows it there. 4 requests. With `c` first, `c1`
    /// and `c2` share wave 1 already, then `d2`'s move takes `c2` away from `c1` and saves nothing,
    /// so the moves would be dropped: 5 requests.
    #[test]
    fn a_call_that_cant_move_doesnt_decide_which_subgraph_goes_first() {
        let calls = "
            c0
            d0 after c0
            d1 after d0
            d2
            c1 after c0
            c2 after d2
        ";
        insta::assert_snapshot!(schedule(calls, false), @r"
        c0
        d0 d2   after c0
        d1      after d0
        c1 c2   after c0 d2
        ");
    }

    /// With entity reuse on, `s3` could copy from `s2`, it asks for less, so the two never share a
    /// request. Both could join `s1` in wave 2 and save an `s` request, but only one can. The one
    /// the planner looks at first does, here `s3`. In wave 2 it runs after `s2`, so it can copy
    /// from it.
    #[test]
    fn of_two_calls_that_could_copy_from_each_other_one_joins() {
        let calls = "
            x1
            x2 after x1
            s1 {c} after x2
            y
            s2 {a b} after y
            s3 {a}
        ";
        insta::assert_snapshot!(schedule(calls, true), @r"
        x1
        y
        x2      after x1
        s2      after y
        s1 s3   after x2
        ");
    }

    /// With entity reuse on, `s2` could copy from `s3`, but it runs before `s3`, so it never does.
    /// That doesn't stop `s3` from joining `s1` in wave 2. `s2` itself can't move: `d` and `e`
    /// wait for it, in waves 1 and 2.
    #[test]
    fn a_call_that_runs_before_its_source_doesnt_hold_it() {
        let calls = "
            x1
            x2 after x1
            s1 {z} after x2
            s2 {a}
            d after s2
            e after d
            y
            s3 {a b} after y
        ";
        insta::assert_snapshot!(schedule(calls, true), @r"
        x1
        s2
        y
        x2      after x1
        d       after s2
        s1 s3   after x2 y
        e       after d
        ");
    }

    /// With entity reuse on, `s3` copies from `s2`: it asks for less and runs a wave later.
    /// `s2` could join `s1` in wave 2 and save an `s` request, but then `s3` would have nothing
    /// to copy from yet, so `s2` stays. `s3` can't move either, `z1` and `z2` wait for it.
    #[test]
    fn a_call_doesnt_move_past_a_call_that_copies_from_it() {
        let calls = "
            x1
            x2 after x1
            s1 {c} after x2
            s2 {a b}
            y
            s3 {a} after y
            z1 after s3
            z2 after z1
        ";
        insta::assert_snapshot!(schedule(calls, true), @r"
        x1
        s2
        y
        x2   after x1
        s3   after y
        s1   after x2
        z1   after s3
        z2   after z1
        ");
    }

    /// Only calls of a query move. In a mutation, a call moved to a later wave could run after
    /// the next mutation field, and read what that field changed. The same calls move in a query.
    #[test]
    fn calls_of_a_mutation_dont_move() {
        let calls = "
            a1
            x
            a2 after x
        ";
        insta::assert_snapshot!(schedule(calls, false), @r"
        x
        a1 a2   after x
        ");
        insta::assert_snapshot!(schedule_operation(calls, OperationKind::Mutation, false), @r"
        a1
        x
        a2   after x
        ");
    }

    /// A cancelled plan stops the scheduler too, also in the middle of comparing thousands of
    /// calls that each ask for something else.
    #[test]
    fn stops_when_planning_is_cancelled() {
        let mut calls: String = (1..=3000).map(|i| format!("s{i} {{f{i}}}\n")).collect();
        calls.push_str("x\ns0 {g} after x\n");
        let (graph, root, _) = call_graph(&calls, OperationKind::Query);
        let token = CancellationToken::new();
        token.cancel();
        let result = schedule_entity_batches(&graph, root, true, &token);
        assert!(matches!(
            result,
            Err(QueryPlanError::CancellationError(
                CancellationError::Cancelled
            ))
        ));
    }

    /// With entity reuse on, calls asking for the same thing could copy from each other, so none
    /// of them share a request. This one is about time: each round places one call, and the rest
    /// of its group is skipped as a whole. Looking at them one by one made it quadratic. Nothing
    /// times it, a slow scheduler only shows as a slow test.
    #[test]
    fn many_calls_asking_for_the_same_thing() {
        let numbers = 1..=3000;
        let ps: Vec<String> = numbers.clone().map(|i| format!("p{i}")).collect();
        let ss: Vec<String> = numbers.map(|i| format!("s{i}")).collect();
        let calls: String = ps
            .iter()
            .zip(&ss)
            .map(|(p, s)| format!("{p}\n{s} after {p}\n"))
            .collect();
        let (ps, ss) = (ps.join(" "), ss.join(" "));
        assert_eq!(schedule(&calls, true), format!("{ps}\n{ss}   after {ps}"));
    }
}
