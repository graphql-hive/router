mod best_path;
pub(crate) mod error;
mod excluded;
pub(crate) mod fragment_groups;
pub(crate) mod path;
pub(crate) mod pathfinder;
pub(crate) mod utils;

use std::{borrow::Cow, collections::VecDeque, rc::Rc};

use crate::query_planner::{
    ast::{
        merge_path::Condition,
        operation::OperationDefinition,
        selection_item::SelectionItem,
        selection_set::{FieldSelection, InlineFragmentSelection, SelectionSet},
    },
    graph::{
        edge::{Edge, PlannerOverrideContext},
        node::{Node, SubgraphTypeSpecialization},
        Graph,
    },
    planner::walker::{path::UnionContext, pathfinder::NavigationTarget},
    state::supergraph_state::{OperationKind, SupergraphDefinition, SupergraphState},
    utils::cancellation::CancellationToken,
};
use best_path::{find_leaf_paths, BestPathTracker};
use error::{Unreachable, WalkOperationError};
use excluded::ExcludedFromLookup;
use path::OperationPath;
use path::SelectionAttributes;
use pathfinder::{PathSearch, SearchCache};
use tracing::{instrument, span, trace, Level};
use utils::get_entrypoints;

pub struct ResolvedOperation<'graph> {
    pub operation_kind: OperationKind,
    pub root_field_groups: Vec<BestPathsPerLeaf<'graph>>,
    /// Root fields of a mutation or subscription that more than one subgraph can run,
    /// by their index in `root_field_groups`, with the paths from each of those subgraphs.
    /// Their spot in `root_field_groups` is left empty, the planner picks one.
    pub entrypoint_choices: Vec<(usize, Vec<BestPathsPerLeaf<'graph>>)>,
}

// TODO: Make a better struct
pub type BestPathsPerLeaf<'graph> = Vec<Vec<OperationPath<'graph>>>;

// TODO: Consider to use VecDeque(fixed_size) if we can predict it?
// TODO: Consider to drop this IR layer and just go with QTP directly.

/// A selection to plan, the paths to it, and for a fragment, the other types it's planned for,
/// see `grouped_items`.
type WorkItem<'graph, 'op> = (&'op SelectionItem, Rc<Vec<OperationPath<'graph>>>);
type ResolutionStack<'graph, 'op> = Vec<WorkItem<'graph, 'op>>;

/// What every step of a walk reads: the graph and what goes with it, the searches it caches, and
/// the fragments planned for more types than their own, see `fragment_groups`.
struct Walk<'graph> {
    graph: &'graph Graph<'graph>,
    supergraph: &'graph SupergraphState,
    override_context: &'graph PlannerOverrideContext,
    cancellation_token: &'graph CancellationToken,
    cache: SearchCache<'graph>,
    groups: Option<&'graph fragment_groups::FragmentGroups>,
}

impl<'graph> Walk<'graph> {
    fn search(&self) -> PathSearch<'graph> {
        PathSearch::new(
            self.graph,
            self.supergraph,
            self.override_context,
            self.cancellation_token,
        )
    }

    /// Nothing is excluded at the walk's level, so a search depends only on where it starts and
    /// what it found from the same node before is reused, see `SearchCache::indirect_paths`.
    fn find_indirect_paths(
        &self,
        path: &OperationPath<'graph>,
        target: &NavigationTarget<'graph, '_>,
    ) -> Result<Vec<OperationPath<'graph>>, WalkOperationError> {
        self.cache.indirect_paths(self.graph, path, target, || {
            self.search().find_indirect_paths(
                path,
                target,
                &ExcludedFromLookup::new(),
                Some(&self.cache),
            )
        })
    }
}

/// `groups` are the fragments planned for more types than their own, see `fragment_groups`.
#[instrument(level = "trace", skip_all)]
pub fn walk_operation<'graph, 'op: 'graph>(
    graph: &'graph Graph<'graph>,
    supergraph: &'graph SupergraphState,
    override_context: &'graph PlannerOverrideContext,
    operation: &'op OperationDefinition,
    cancellation_token: &'graph CancellationToken,
    groups: Option<&'graph fragment_groups::FragmentGroups>,
) -> Result<ResolvedOperation<'graph>, WalkOperationError> {
    let operation_kind = operation
        .operation_kind
        .clone()
        .unwrap_or(OperationKind::Query);
    let (op_type, selection_set) = operation.parts();
    trace!("operation is of type {:?}", op_type);

    let root_entrypoints = get_entrypoints(graph, op_type)?;
    let initial_paths: Rc<Vec<OperationPath<'graph>>> = Rc::new(
        root_entrypoints
            .iter()
            .map(|edge| OperationPath::new_entrypoint(edge))
            .collect(),
    );

    let mut paths_grouped_by_root_field: Vec<BestPathsPerLeaf> =
        Vec::with_capacity(operation.selection_set.items.len());
    let walk = Walk {
        graph,
        supergraph,
        override_context,
        cancellation_token,
        cache: SearchCache::default(),
        groups,
    };
    let walk = &walk;

    // mutations and subscriptions, see below
    let one_subgraph_per_root_field = !matches!(operation_kind, OperationKind::Query);
    let mut entrypoint_choices = Vec::new();

    // It's critical to iterate over root fiels and preserve their original order
    for selection_item in selection_set.items.iter() {
        // A mutation field has to run in one subgraph, or its side effects happen twice.
        // Same for a subscription field, two event streams can't be put together.
        // Walking from all entrypoints at once lets each leaf pick its own subgraph,
        // so these get walked from one entrypoint at a time, and the planner picks one walk.
        // The leaves the picked subgraph doesn't have come through entity calls from there.
        if !one_subgraph_per_root_field || initial_paths.len() < 2 {
            paths_grouped_by_root_field.push(walk.root_field(selection_item, &initial_paths)?);
            continue;
        }

        let mut choices = Vec::new();
        for entrypoint in initial_paths.iter() {
            match walk.root_field(selection_item, &Rc::new(vec![entrypoint.clone()])) {
                Ok(paths_per_leaf) => choices.push(paths_per_leaf),
                Err(WalkOperationError::NoPathsFound(_)) => {}
                Err(err) => return Err(err),
            }
        }

        match choices.len() {
            // Walking from all of them at once gives the error to show. If it works anyway,
            // it splits the field across subgraphs, and that's never a plan for it.
            0 => {
                walk.root_field(selection_item, &initial_paths)?;
                return Err(WalkOperationError::NoPathsFound(Unreachable::Selection(
                    selection_item.to_string(),
                )));
            }
            1 => paths_grouped_by_root_field.extend(choices),
            _ => {
                entrypoint_choices.push((paths_grouped_by_root_field.len(), choices));
                paths_grouped_by_root_field.push(Vec::new());
            }
        }
    }

    Ok(ResolvedOperation {
        operation_kind,
        root_field_groups: paths_grouped_by_root_field,
        entrypoint_choices,
    })
}

impl<'graph> Walk<'graph> {
    /// The paths to every leaf of a root field, starting from `initial_paths`.
    fn root_field<'op: 'graph>(
        &self,
        selection_item: &'op SelectionItem,
        initial_paths: &Rc<Vec<OperationPath<'graph>>>,
    ) -> Result<BestPathsPerLeaf<'graph>, WalkOperationError> {
        let mut stack_to_resolve: VecDeque<WorkItem> = VecDeque::new();
        stack_to_resolve.push_back((selection_item, Rc::clone(initial_paths)));

        let mut paths_per_leaf: Vec<Vec<OperationPath<'graph>>> = vec![];

        while let Some((selection_item, paths)) = stack_to_resolve.pop_front() {
            self.cancellation_token.bail_if_cancelled()?;
            let (next_stack_to_resolve, new_paths_per_leaf) =
                process_selection(self, selection_item, &paths, false)?;

            paths_per_leaf.extend(new_paths_per_leaf);
            for item in next_stack_to_resolve.into_iter().rev() {
                stack_to_resolve.push_front(item);
            }
        }

        Ok(paths_per_leaf)
    }
}

/// The types of a fragment planned for several, see `SelectionAttributes::types`, that can be
/// where `path` is. A field that returns a union or an interface leads to a node per type it can
/// be, each with its own `🔮` move, and a field one subgraph narrows, like `media: [Book]` where
/// it's `[Media]` elsewhere, has the one for `Book` only there: `Movie` objects don't come from
/// it.
fn reachable_types<'t>(
    graph: &Graph<'_>,
    path: &OperationPath<'_>,
    types: &'t [String],
) -> Vec<&'t String> {
    let tail = path.tail();
    // the nodes the path's last field leads to, its tail among them. A `... on Union @include`
    // around the fragment adds a selfie edge after the field, it doesn't move anywhere.
    let field_targets: Vec<petgraph::graph::NodeIndex> = path
        .segments_rev()
        .find(|segment| !matches!(graph.edge(segment.edge_index), Ok(Edge::Selfie(_))))
        .and_then(|segment| {
            let Ok(Edge::FieldMove(field)) = graph.edge(segment.edge_index) else {
                return None;
            };
            let head = graph.get_edge_head(&segment.edge_index).ok()?;
            Some(
                graph
                    .edges_from(head)
                    .filter(|edge| {
                        matches!(edge.weight(), Edge::FieldMove(other) if other.name == field.name)
                    })
                    .map(|edge| edge.target())
                    .collect(),
            )
        })
        .unwrap_or_else(|| vec![tail]);
    let reachable = |type_name: &String| {
        field_targets.iter().any(|&node| {
            graph
                .edges_from(node)
                .any(|edge| matches!(edge.weight(), Edge::AbstractMove(name) if name == type_name))
        })
    };
    // a member the subgraphs a path could take for a union field don't all return isn't there,
    // see `narrow_partial_union_paths`
    types
        .iter()
        .filter(|type_name| {
            path.union_context
                .as_ref()
                .is_none_or(|context| context.is_shared(type_name))
                && reachable(type_name)
        })
        .collect()
}

/// `attributes` planned for `types`: the same `Rc` when they're all of them.
fn planned_for(attributes: &Rc<SelectionAttributes>, types: &[&String]) -> Rc<SelectionAttributes> {
    if attributes
        .types
        .as_ref()
        .is_some_and(|all| all.len() == types.len())
    {
        return Rc::clone(attributes);
    }
    Rc::new(SelectionAttributes {
        types: Some(types.iter().map(|name| (*name).clone()).collect()),
        ..(**attributes).clone()
    })
}

/// A field one subgraph narrows, like `media: [Book]` where it's `[Media]` elsewhere, holds the
/// types every subgraph a path could take for it returns, see `Graph::narrowed_fields`. Only the
/// subgraphs these paths go to count, after keys and `@override`: one the operation can't get to
/// says nothing about these objects. A fragment on another type gets `__typename` only, in every
/// subgraph, as a union with fewer members in one subgraph does.
fn hold_narrowed_types<'graph>(graph: &'graph Graph<'graph>, paths: &mut [OperationPath<'graph>]) {
    if graph.narrowed_fields.is_empty() {
        return;
    }
    let mut held: Option<Vec<&'graph str>> = None;
    for path in paths.iter() {
        let Some(segment) = path.last_segment.as_ref() else {
            continue;
        };
        let Ok(Edge::FieldMove(field)) = graph.edge(segment.edge_index) else {
            continue;
        };
        let Ok(head) = graph.get_edge_head(&segment.edge_index) else {
            continue;
        };
        let Ok(head) = graph.node(head) else {
            continue;
        };
        let returned = graph
            .narrowed_fields
            .get(&(head.name_str(), field.name))
            .zip(head.subgraph_name())
            .and_then(|(per_subgraph, subgraph)| per_subgraph.get(subgraph));
        match (&mut held, returned) {
            (_, None) => {}
            (None, Some(types)) => held = Some(types.clone()),
            (Some(so_far), Some(types)) => so_far.retain(|name| types.contains(name)),
        }
    }
    let Some(held) = held else {
        return;
    };
    let held: Rc<[&'graph str]> = held.into();
    for path in paths {
        path.held = Some(Rc::clone(&held));
    }
}

/// The types `item` is planned for, when it's a fragment planned for several.
fn types_of(walk: &Walk<'_>, item: &SelectionItem) -> Option<Rc<[String]>> {
    walk.groups?.of(item)?.types.clone()
}

fn process_selection<'graph, 'op: 'graph>(
    walk: &Walk<'graph>,
    selection_item: &'op SelectionItem,
    paths: &[OperationPath<'graph>],
    local_only: bool,
) -> Result<
    (
        ResolutionStack<'graph, 'op>,
        Vec<Vec<OperationPath<'graph>>>,
    ),
    WalkOperationError,
> {
    let mut stack_to_resolve: ResolutionStack = vec![];
    let mut paths_per_leaf: Vec<Vec<OperationPath<'graph>>> = vec![];

    match selection_item {
        SelectionItem::InlineFragment(fragment) => {
            // the types it's planned for, when it's planned for several
            let group = walk.groups.and_then(|groups| groups.of(selection_item));
            let (next_selection_items, new_paths_per_leaf) =
                process_inline_fragment(walk, fragment, group, paths, local_only)?;
            paths_per_leaf.extend(new_paths_per_leaf);
            stack_to_resolve.extend(next_selection_items);
        }
        SelectionItem::Field(field) => {
            // Only fragments look at `local_only`, fields can always jump.
            let (next_selection_items, new_paths_per_leaf) = process_field(walk, field, paths)?;
            paths_per_leaf.extend(new_paths_per_leaf);
            stack_to_resolve.extend(next_selection_items);
        }
        SelectionItem::FragmentSpread(_) => {
            // No processing needed for FragmentSpread
        }
    }

    Ok((stack_to_resolve, paths_per_leaf))
}

#[instrument(level = "trace", skip_all)]
fn process_selection_set<'graph, 'op: 'graph>(
    walk: &Walk<'graph>,
    selection_set: &'op SelectionSet,
    paths: &[OperationPath<'graph>],
    local_only: bool,
) -> Result<
    (
        ResolutionStack<'graph, 'op>,
        Vec<Vec<OperationPath<'graph>>>,
    ),
    WalkOperationError,
> {
    let mut stack_to_resolve: ResolutionStack = vec![];
    let mut paths_per_leaf: Vec<Vec<OperationPath<'graph>>> = vec![];

    for item in selection_set.items.iter() {
        let (next_stack_to_resolve, new_paths_per_leaf) =
            process_selection(walk, item, paths, local_only)?;
        paths_per_leaf.extend(new_paths_per_leaf);
        stack_to_resolve.extend(next_stack_to_resolve);
    }

    Ok((stack_to_resolve, paths_per_leaf))
}

#[instrument(level = "trace", skip_all, fields(
  type_condition = fragment.type_condition,
))]
fn process_inline_fragment<'graph, 'op: 'graph>(
    walk: &Walk<'graph>,
    fragment: &'op InlineFragmentSelection,
    group: Option<&'graph Rc<SelectionAttributes>>,
    paths: &[OperationPath<'graph>],
    local_only: bool,
) -> Result<
    (
        ResolutionStack<'graph, 'op>,
        Vec<Vec<OperationPath<'graph>>>,
    ),
    WalkOperationError,
> {
    let Walk {
        graph,
        supergraph,
        cancellation_token,
        ..
    } = walk;
    trace!(
        "Processing inline fragment '{}' on type '{}' (skip: {:?}, include: {:?}) through {} possible paths",
        fragment.selections,
        fragment.type_condition,
        fragment.include_if,
        fragment.skip_if,
        paths.len()
    );

    cancellation_token.bail_if_cancelled()?;

    // a fragment on the tail's own type always applies, so there's no `... on X` to look for
    //  - interfaces - `... on Interface` - we look for the interface's fields.
    //  - object types - `... on Object` - we look for the object's fields.
    //  - union types - `... on Union` on a field that returns the union. The tail is one of the
    //    union's member nodes, named after the union, and the path stays on that member.
    // without a condition we go straight to the fragment's selections, with one the fragment is
    // kept through a selfie edge, every one of these nodes has one
    //
    // The type at the path's tail when the fragment applies to all of it: the fragment's type,
    // or, for a fragment on an interface or a union, one that's all of it, like `Book` or
    // `Readable` for `... on Media`. A path there is where the fragment is already, it has
    // nothing to look for, and a move to `Media` from `Book` doesn't exist anyway. Not for a
    // fragment on an object: `Account` whose only type is `User` is still a node without
    // `User`'s fields. One at an interface object that got to the type with
    // `🔎 Type` has no selfie edge, its tail is still the interface object, so it takes that type
    // condition again.
    let applies_at =
        |path: &OperationPath<'graph>| -> Result<Option<&'graph str>, WalkOperationError> {
            let Node::SubgraphType(t) = graph.node(path.tail())? else {
                return Ok(None);
            };
            if t.name == fragment.type_condition {
                return Ok(Some(t.name));
            }
            let abstract_type = matches!(
                supergraph.definitions.get(&fragment.type_condition),
                Some(SupergraphDefinition::Interface(_) | SupergraphDefinition::Union(_))
            );
            let within = abstract_type
                && supergraph
                    .all_possible_types(&fragment.type_condition)
                    .is_some_and(|possible| {
                        possible.contains(t.name)
                            || supergraph.all_possible_types(t.name).is_some_and(|own| {
                                !own.is_empty() && own.iter().all(|name| possible.contains(name))
                            })
                    });
            Ok(within.then_some(t.name))
        };
    // the types the fragment is planned for, see `SelectionAttributes::types`, when it's
    // planned for several
    let types = group.and_then(|attributes| attributes.types.as_deref());
    // the type of the group a path is at already, like `Book` under a field that returns
    // `Book` there
    let at_a_planned_type =
        |path: &OperationPath<'graph>| -> Result<Option<&'graph str>, WalkOperationError> {
            let Node::SubgraphType(t) = graph.node(path.tail())? else {
                return Ok(None);
            };
            let planned = types.is_some_and(|types| types.iter().any(|name| name == t.name));
            Ok(planned.then_some(t.name))
        };
    let condition: Option<Condition> = fragment.into();
    // A path at the type has nothing to look for: without a condition it goes straight to the
    // fragment's selections, with one it keeps the fragment through a selfie edge. Its objects
    // are all of the type, so the other types planned with it aren't there. `None` when there's
    // no selfie to keep the condition on: a narrowed field's node in a subgraph that doesn't
    // define the interface, which can't take `... on Media` there.
    let stay_at = |path: &OperationPath<'graph>,
                   type_name: &'graph str|
     -> Result<Option<OperationPath<'graph>>, WalkOperationError> {
        match &condition {
            None => Ok(Some(path.clone())),
            Some(condition) => walk
                .search()
                .find_self_referencing_direct_path(path, type_name, condition),
        }
    };
    // A narrowed field's node in a subgraph without the interface or the union has no selfie to
    // keep `... on Media @skip(if: $v)` on. When the field holds one type there, like `media:
    // [Book]`, the fragment reads the same as `... on Book @skip(if: $v)`, so the condition goes
    // on the move to that type. When it holds more, like `media: [Readable]` with `Book` and
    // `Magazine`, it reads as `... on Readable @skip(if: $v)`, kept with the node's selfie on
    // `Readable`. A union's node is one member's already. `None` for any other path.
    let on_held_type = |path: &OperationPath<'graph>|
     -> Result<Option<OperationPath<'graph>>, WalkOperationError> {
        let Some(condition) = &condition else {
            return Ok(None);
        };
        let held = match graph.node(path.tail())? {
            Node::SubgraphType(t) if t.name == fragment.type_condition => match &t.specialization {
                Some(SubgraphTypeSpecialization::Narrowed(narrowed)) => match path.held.as_deref() {
                    Some([held]) => Some(*held),
                    _ => {
                        return walk.search().find_self_referencing_direct_path(
                            path,
                            narrowed.to,
                            condition,
                        )
                    }
                },
                Some(SubgraphTypeSpecialization::UnionMembers(members)) => {
                    Some(members.object_type_name)
                }
                _ => None,
            },
            _ => None,
        };
        match held {
            Some(held) => walk.search().find_direct_path(
                path,
                &NavigationTarget::ConcreteType(held, Some(condition.clone()), None),
            ),
            None => Ok(None),
        }
    };

    let first_at_the_type = match paths.first() {
        Some(first) => applies_at(first)?.is_some(),
        None => false,
    };
    if types.is_none() && first_at_the_type {
        // It's the same type and no conditions are applied, we can skip the fragment processing
        // and go directly to its selections.
        if condition.is_none()
            && paths.iter().skip(1).try_fold(true, |all, path| {
                Ok::<_, WalkOperationError>(all && applies_at(path)?.is_some())
            })?
        {
            return process_selection_set(walk, &fragment.selections, paths, local_only);
        }

        // Otherwise each path on its own: one at the type stays there, any other takes the type
        // condition, with the types planned with it.
        let mut next_paths: Vec<OperationPath<'graph>> = Vec::with_capacity(paths.len());
        for path in paths {
            let path_span = span!(
                Level::TRACE,
                "explore_path",
                path = path.pretty_print(graph)
            );
            let _enter = path_span.enter();

            let direct_path = if let Some(type_name) = applies_at(path)? {
                match stay_at(path, type_name)? {
                    Some(stayed) => Some(stayed),
                    None => on_held_type(path)?,
                }
            } else {
                walk.search().find_direct_path(
                    path,
                    &NavigationTarget::ConcreteType(
                        &fragment.type_condition,
                        condition.clone(),
                        None,
                    ),
                )?
            };

            if let Some(direct_path) = direct_path {
                trace!("advanced: {}", path.pretty_print(graph));
                next_paths.push(direct_path);
            }
        }

        if next_paths.is_empty() {
            return Err(WalkOperationError::NoPathsFound(Unreachable::Selection(
                fragment.type_condition.to_string(),
            )));
        }

        // Now process the selections under the fragment using the advanced paths
        return process_selection_set(walk, &fragment.selections, &next_paths, local_only);
    }

    trace!(
        "Trying to advance to: ... on {}, through {} possible paths",
        fragment.type_condition,
        paths.len()
    );

    // Takes `... on type_name` from `path`, planned with `group`'s types. False when no path
    // leads there.
    let advance = |next_paths: &mut Vec<OperationPath<'graph>>,
                   path: &OperationPath<'graph>,
                   type_name: &'graph str,
                   group: Option<Rc<SelectionAttributes>>|
     -> Result<bool, WalkOperationError> {
        let target = NavigationTarget::ConcreteType(type_name, fragment.into(), group);
        let direct_path = walk.search().find_direct_path(path, &target)?;

        let found_direct_path = direct_path.is_some();
        trace!("Direct path to {} found: {}", type_name, found_direct_path);
        if let Some(direct_path) = direct_path {
            trace!("advanced: {}", path.pretty_print(graph));
            next_paths.push(direct_path);
        }

        let mut found_indirect_paths = false;
        if !local_only {
            let indirect_paths = walk.find_indirect_paths(path, &target)?;

            found_indirect_paths = !indirect_paths.is_empty();
            if found_indirect_paths {
                trace!("advanced: {}", path.pretty_print(graph));
                // One best path per subgraph. Keep them all: the fields under the fragment
                // may only exist in one of them (the first is not always the right one).
                next_paths.extend(indirect_paths);
            }
        }

        Ok(found_direct_path || found_indirect_paths)
    };

    // A fragment planned for several types has no first one. A path at one of them stays there.
    // Any other takes the first of them, by name, its field leads to, with all the ones it leads
    // to planned with it: the paths at a union field's member nodes, one per type, then make one
    // path for the field, not one each. Once every path is seen, a path that couldn't take that
    // type takes another one no path got to. Neither the order the types were written in nor
    // the order of the paths decides.
    let mut next_paths: Vec<OperationPath<'graph>> = Vec::with_capacity(paths.len());
    // a path at the type that couldn't keep the fragment's condition, see `stay_at`
    let mut dropped_at_the_type = false;
    // the types some path got to, and the paths that got to none, with the types they lead to
    let mut covered: Vec<&String> = vec![];
    let mut missed: Vec<(&OperationPath<'graph>, Vec<&String>)> = vec![];
    for path in paths {
        let path_span = span!(
            Level::TRACE,
            "explore_path",
            path = path.pretty_print(graph)
        );
        let _enter = path_span.enter();

        // the types the field the path took can hold, see `hold_narrowed_types`
        let held = path.held.as_deref();
        let holds = |type_name: &str| {
            held.is_none_or(|held| {
                held.contains(&type_name)
                    || supergraph
                        .all_possible_types(type_name)
                        .is_some_and(|possible| held.iter().any(|name| possible.contains(*name)))
            })
        };
        match (types, group) {
            (Some(types), Some(group)) => {
                if let Some(type_name) = at_a_planned_type(path)? {
                    match stay_at(path, type_name)? {
                        Some(stayed) => next_paths.push(stayed),
                        None => match on_held_type(path)? {
                            Some(held) => next_paths.push(held),
                            None => dropped_at_the_type = true,
                        },
                    }
                    continue;
                }
                let mut reachable = reachable_types(graph, path, types);
                reachable.retain(|name| holds(name));
                match reachable.first() {
                    Some(&first) => {
                        let found = advance(
                            &mut next_paths,
                            path,
                            first,
                            Some(planned_for(group, &reachable)),
                        )?;
                        if found {
                            covered.extend(reachable.iter().copied());
                        } else {
                            missed.push((path, reachable));
                        }
                    }
                    // none it moves to directly: each may still be found through another subgraph
                    None => {
                        for name in types.iter().filter(|name| holds(name)) {
                            if advance(
                                &mut next_paths,
                                path,
                                name,
                                Some(planned_for(group, &[name])),
                            )? {
                                break;
                            }
                        }
                    }
                }
            }
            _ => {
                if holds(&fragment.type_condition) {
                    // A path the fragment applies at that isn't the first one is kept the way
                    // the first one would be, so the order of the paths doesn't decide whether
                    // it's kept.
                    if let Some(type_name) = applies_at(path)? {
                        match &condition {
                            None => next_paths.push(path.clone()),
                            Some(_) => match stay_at(path, type_name)? {
                                Some(stayed) => next_paths.push(stayed),
                                None => next_paths.extend(on_held_type(path)?),
                            },
                        }
                    }
                    advance(&mut next_paths, path, &fragment.type_condition, None)?;
                }
            }
        }
    }
    if let Some(group) = group {
        for (path, reachable) in missed {
            for &name in reachable.iter().filter(|name| !covered.contains(name)) {
                if advance(
                    &mut next_paths,
                    path,
                    name,
                    Some(planned_for(group, &reachable)),
                )? {
                    break;
                }
            }
        }
    }

    // The `__typename` only is for a type that can't be where the paths are. A path that's at
    // the type, or at one that's all of it, means it is there, and the fragment's fields would
    // be fetched nowhere.
    if next_paths.is_empty()
        && (dropped_at_the_type
            || paths.iter().try_fold(false, |any, path| {
                Ok::<_, WalkOperationError>(any || applies_at(path)?.is_some())
            })?)
    {
        return Err(WalkOperationError::NoPathsFound(Unreachable::Selection(
            fragment.type_condition.to_string(),
        )));
    }

    if next_paths.is_empty() {
        return Ok((vec![], vec![typename_leaf(walk, paths)?]));
    }

    process_selection_set(walk, &fragment.selections, &next_paths, local_only)
}

/// `__typename` read at `paths`, the best of them, for a selection that has nothing else to
/// read there.
fn typename_leaf<'graph>(
    walk: &Walk<'graph>,
    paths: &[OperationPath<'graph>],
) -> Result<Vec<OperationPath<'graph>>, WalkOperationError> {
    let graph = walk.graph;
    let mut tracker = BestPathTracker::new(graph);

    for path in paths {
        let path_span = span!(
            Level::TRACE,
            "explore_path",
            path = path.pretty_print(graph)
        );
        let _enter = path_span.enter();
        let direct_paths = walk.search().find_direct_paths(
            path,
            &NavigationTarget::field(&FieldSelection::new_typename()),
        )?;

        trace!("Direct paths found: {}", direct_paths.len());

        if !direct_paths.is_empty() {
            for p in direct_paths {
                tracker.add(p)?;
            }
        } else {
            return Err(WalkOperationError::NoPathsFound(Unreachable::Selection(
                "__typename".to_string(),
            )));
        }
    }

    let next_paths = tracker.get_best_paths();

    if next_paths.is_empty() {
        return Err(WalkOperationError::NoPathsFound(Unreachable::Selection(
            "__typename".to_string(),
        )));
    }

    Ok(find_leaf_paths(next_paths))
}

/// The same union may have different members in different subgraphs.
/// For example:
///
/// - graph A: Action = Common | OnlyA
/// - graph B: Action = Common | OnlyB
///
/// If the planner still has valid candidate paths through both A and B,
/// the response shape must not depend on which path wins later.
/// In that case we keep only members that are available in every candidate graph.
///
/// In the example above, only `Common` is safe to keep.
fn narrow_partial_union_paths<'graph>(paths: &mut Vec<OperationPath<'graph>>) {
    if paths.len() <= 1 {
        return;
    }

    let Some(union_context) = paths.first().and_then(|path| path.union_context.as_ref()) else {
        return;
    };

    let all_same_field = paths.iter().all(|path| {
        path.union_context
            .as_ref()
            .is_some_and(|ctx| ctx.eq_field(union_context))
    });

    if !all_same_field {
        return;
    }

    // Collect the union members that each subgraph can return.
    //
    // All paths through the same graph share the same `possible_members` because they originate
    // from the same `UnionMembersData` (one per graph). We only need to record each graph's member
    // set once — no accumulation is required.
    let mut members_per_graph: Vec<&UnionContext<'graph>> = Vec::new();

    for path in paths.iter() {
        let Some(context) = path.union_context.as_ref() else {
            return;
        };

        if !context.eq_field(union_context) {
            return;
        }

        if !members_per_graph
            .iter()
            .any(|existing_context| existing_context.subgraph == context.subgraph)
        {
            members_per_graph.push(context);
        }
    }

    if members_per_graph.len() <= 1 {
        return;
    }

    let least_members_context = members_per_graph
        .iter()
        .min_by_key(|context| context.possible_members_len())
        // It's safe as we checked that `members_per_graph` has at least two entries above
        .expect("members_per_graph has at least two entries");

    // Start from the smallest member list.
    // Then shrink it with each graph until only shared members remain.
    let mut shared_members = least_members_context.possible_members();

    for context in &members_per_graph {
        shared_members.retain(|member| context.can_resolve_member(member));

        if shared_members.is_empty() {
            // No union member exists in every candidate subgraph.
            // None of these paths is safe to keep.
            paths.clear();
            return;
        }
    }

    let shared: Rc<[&'graph str]> = shared_members.into();
    paths.retain_mut(|path| {
        // It's safe to unwrap as we checked that `union_context` exists already
        let context = path
            .union_context
            .as_mut()
            .expect("union context should exist at this point");

        // Keep only paths whose current member is shared
        if !shared.contains(&context.member_name) {
            return false;
        }

        // This path already represents one member, so keep only that member.
        context.set_possible_member(context.member_name);
        context.set_shared_members(Rc::clone(&shared));
        true
    });
}

#[instrument(level = "trace", skip_all, fields(
  field_name = &field.name,
  leaf = field.is_leaf()
))]
fn process_field<'graph, 'op: 'graph>(
    walk: &Walk<'graph>,
    field: &'op FieldSelection,
    paths: &[OperationPath<'graph>],
) -> Result<
    (
        ResolutionStack<'graph, 'op>,
        Vec<Vec<OperationPath<'graph>>>,
    ),
    WalkOperationError,
> {
    let Walk {
        graph,
        supergraph,
        cancellation_token,
        ..
    } = walk;
    let mut next_stack_to_resolve: ResolutionStack = vec![];
    let mut paths_per_leaf: Vec<Vec<OperationPath<'graph>>> = vec![];
    let mut tracker = BestPathTracker::new(graph);

    trace!(
        "Trying to advance to: {} through {} possible paths",
        field,
        paths.len()
    );

    cancellation_token.bail_if_cancelled()?;

    let mut target_subgraph_ids_cache = None;
    // built once, so every path into the field shares its alias and arguments
    let direct_target = NavigationTarget::field(field);

    for path in paths {
        let path_span = span!(
            Level::TRACE,
            "explore_path",
            path = path.pretty_print(graph)
        );
        let _enter = path_span.enter();

        let mut advanced = false;

        let direct_paths = walk.search().find_direct_paths(path, &direct_target)?;
        trace!("Direct paths found: {}", direct_paths.len());

        // A leaf reached without leaving the subgraph can't be beaten by going elsewhere, unless
        // it needs `@requires`: that's another fetch and wave, and a subgraph that has the field
        // without requirements may be one hop away.
        let found_direct_paths_to_leaf = field.is_leaf()
            && direct_paths.iter().any(|direct_path| {
                direct_path
                    .last_segment
                    .as_ref()
                    .is_none_or(|segment| segment.requirement_tree.is_none())
            });

        if !direct_paths.is_empty() {
            advanced = true;
            for direct_path in direct_paths {
                tracker.add(direct_path)?;
            }
        }

        if !found_direct_paths_to_leaf {
            let has_indirect_candidates = graph.entity_moves_from(path.tail()).next().is_some();

            if has_indirect_candidates {
                if target_subgraph_ids_cache.is_none() {
                    target_subgraph_ids_cache =
                        Some(field_target_subgraph_ids(supergraph, field, paths, graph)?);
                }
                let target_subgraph_ids = target_subgraph_ids_cache
                    .as_ref()
                    .and_then(|ids| ids.as_deref());

                let target = direct_target.in_subgraphs(target_subgraph_ids);
                let indirect_paths = walk.find_indirect_paths(path, &target)?;
                trace!("Indirect paths found: {}", indirect_paths.len());

                if !indirect_paths.is_empty() {
                    advanced = true;
                    for indirect_path in indirect_paths {
                        tracker.add(indirect_path)?;
                    }
                }
            } else {
                trace!(
                    "Skipping indirect lookup for '{}' at tail {} because there are no entity/interface-object outgoing edges",
                    field.name,
                    path.tail().index()
                );
            }
        }

        trace!(
            "{}: {}",
            if advanced {
                "advanced"
            } else {
                "failed to advance"
            },
            path.pretty_print(graph)
        );
    }

    let mut next_paths = tracker.get_best_paths();
    narrow_partial_union_paths(&mut next_paths);
    if !field.is_leaf() {
        hold_narrowed_types(graph, &mut next_paths);
    }
    if next_paths.is_empty() {
        return Err(WalkOperationError::NoPathsFound(unreachable_field(
            graph, field, paths,
        )?));
    }

    let mut local_only = false;
    if !field.is_leaf() {
        let field_move_paths: Vec<_> = next_paths
            .iter()
            .filter(|path| {
                path.last_segment.as_ref().is_some_and(|seg| {
                    matches!(graph.edge(seg.edge_index).unwrap(), Edge::FieldMove(_))
                })
            })
            .collect();

        if !field_move_paths.is_empty() {
            let edge_index = field_move_paths[0]
                .last_segment
                .as_ref()
                .unwrap()
                .edge_index;

            let head_index = graph.get_edge_head(&edge_index)?;
            let tail_index = graph.get_edge_tail(&edge_index)?;

            let head = graph.node(head_index)?;
            let tail = graph.node(tail_index)?;

            let parent_type_name = head.name_str();
            let parent_def = supergraph
                .definitions
                .get(parent_type_name)
                .ok_or_else(|| WalkOperationError::TypeNotFound(parent_type_name.to_string()))?;

            let field_def = parent_def.fields().get(&field.name).ok_or_else(|| {
                WalkOperationError::FieldNotFound(
                    field.name.to_string(),
                    parent_type_name.to_string(),
                )
            })?;

            let output_type = supergraph
                .definitions
                .get(tail.name_str())
                .ok_or_else(|| WalkOperationError::TypeNotFound(tail.name_str().to_string()))?;

            if output_type.is_interface_type() && field_def.is_shared {
                // with one type, the query planner can decide which subgraph to use, based on
                // the fragment's type condition. A fragment planned for several types stands for
                // all of them.
                let fragment_types: usize = field
                    .selections
                    .items
                    .iter()
                    .filter(|item| matches!(item, SelectionItem::InlineFragment(_)))
                    .map(|item| types_of(walk, item).map_or(1, |types| types.len()))
                    .sum();
                local_only = fragment_types > 1;
            }
        }
    }

    if local_only {
        let path_span = span!(
            Level::TRACE,
            "Shareable interface detected. Validating that sub-selections can be resolved from a single path."
        );
        let _enter = path_span.enter();
        let mut valid_paths_for_children: Vec<OperationPath<'graph>> =
            Vec::with_capacity(next_paths.len());
        for candidate_path in &next_paths {
            let mut all_children_resolvable = true;
            // We don't need the results of the sub-walk here, only whether it was successful
            for child_selection in &field.selections.items {
                // a fragment normalization emptied, like `... on Book @include(if: $v)` left
                // without its always-skipped field, has nothing to resolve anywhere
                if matches!(child_selection, SelectionItem::InlineFragment(fragment) if fragment.selections.is_empty())
                {
                    continue;
                }
                let finding = process_selection(
                    walk,
                    child_selection,
                    std::slice::from_ref(candidate_path),
                    true,
                );

                match finding {
                    Ok((child_stack, child_leaves)) => {
                        if child_leaves.is_empty() && child_stack.is_empty() {
                            all_children_resolvable = false;
                            trace!(
                                "Path {} failed to resolve child '{}' locally.",
                                candidate_path.pretty_print(graph),
                                child_selection
                            );
                            break; // This candidate_path is invalid.
                        }
                    }
                    Err(WalkOperationError::NoPathsFound(_)) => {
                        all_children_resolvable = false;
                        break; // This candidate_path is invalid.
                    }
                    // a timeout or a broken graph isn't about this path, pass it on
                    Err(error) => return Err(error),
                }
            }

            if all_children_resolvable {
                trace!(
                    "Path {} can resolve all children locally and is valid.",
                    candidate_path.pretty_print(graph)
                );
                valid_paths_for_children.push(candidate_path.clone());
            }
        }
        next_paths = valid_paths_for_children;
        if !field.is_leaf() && next_paths.is_empty() {
            // If no single path could satisfy all children, we have no valid way forward.
            return Err(WalkOperationError::NoPathsFound(unreachable_field(
                graph, field, paths,
            )?));
        }
    }

    if field.is_leaf() {
        paths_per_leaf.push(find_leaf_paths(next_paths));
    } else if field.selections.items.iter().all(
        |item| matches!(item, SelectionItem::InlineFragment(fragment) if fragment.selections.is_empty()),
    ) {
        // every fragment under it was emptied by normalization, like `... on Book @include(if:
        // $v)` left without its always-skipped field, but the field is still in the response
        paths_per_leaf.push(typename_leaf(walk, &next_paths)?);
    } else {
        trace!("Found {} paths", next_paths.len());
        let next_paths = Rc::new(next_paths);
        for next_selection_items in field.selections.items.iter() {
            next_stack_to_resolve.push((next_selection_items, Rc::clone(&next_paths)));
        }
    }

    Ok((next_stack_to_resolve, paths_per_leaf))
}

/// The subgraphs that can resolve `field` on the types the paths end at, as sorted indices
/// into `SupergraphState::subgraph_names`. Borrowed from the field when that's one type,
/// merged when it's several.
fn field_target_subgraph_ids<'s>(
    supergraph: &'s SupergraphState,
    field: &FieldSelection,
    paths: &[OperationPath<'_>],
    graph: &Graph<'_>,
) -> Result<Option<Cow<'s, [u16]>>, WalkOperationError> {
    let mut target_subgraph_ids: Option<Cow<'s, [u16]>> = None;

    for path in paths {
        let parent_type_name = graph.node(path.tail())?.name_str();
        let Some(field_def) = supergraph
            .definitions
            .get(parent_type_name)
            .and_then(|parent_def| parent_def.fields().get(&field.name))
        else {
            continue;
        };
        let field_ids = &field_def.resolvable_in[..];

        target_subgraph_ids = Some(match target_subgraph_ids {
            None => Cow::Borrowed(field_ids),
            // Paths mostly end at the same type, so there's nothing new to add.
            Some(ids) if field_ids.iter().all(|id| ids.contains(id)) => ids,
            Some(ids) => {
                let mut merged = ids.into_owned();
                merged.extend_from_slice(field_ids);
                merged.sort_unstable();
                merged.dedup();
                Cow::Owned(merged)
            }
        });
    }

    Ok(target_subgraph_ids.filter(|ids| !ids.is_empty()))
}

/// `field` as the walker failed to reach it: with the type the paths to it were at, so what
/// happens next doesn't have to guess which field it was from its name.
fn unreachable_field(
    graph: &Graph<'_>,
    field: &FieldSelection,
    paths: &[OperationPath<'_>],
) -> Result<Unreachable, WalkOperationError> {
    let type_name = match paths.first() {
        Some(path) => graph.node(path.tail())?.name_str().to_string(),
        None => String::new(),
    };
    Ok(Unreachable::Field {
        type_name,
        field_name: field.name.to_string(),
    })
}
