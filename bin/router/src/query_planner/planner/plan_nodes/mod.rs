use crate::query_planner::ast::requires::RequiresSelectionSet;
use crate::query_planner::{
    ast::{
        document::Document,
        fragment::FragmentDefinition,
        merge_path::Condition,
        minification::minify_operation,
        operation::{split_group, OperationDefinition, PlanningFetchOperation, VariableDefinition},
        selection_item::SelectionItem,
        selection_set::{FieldSelection, SelectionSet},
        value::Value,
    },
    planner::{
        fetch::{
            fetch_step_data::{FetchStepData, FetchStepKind},
            selections::FetchStepSelections,
        },
        QueryPlannerOptions,
    },
    state::supergraph_state::{OperationKind, SupergraphState, TypeNode},
    utils::pretty_display::{get_indent, PrettyDisplay},
};
use serde::{Deserialize, Serialize};

mod state;
pub use state::{Executable, FetchIdList, PlanState, Planning};
pub mod dependencies;
use crate::query_planner::planner::error::QueryPlanError;
use crate::query_planner::planner::query_plan::QUERY_PLAN_KIND;
use dependencies::PlanSchedule;

/// A fetch's number in its plan, from the planner. It names the fetch in `depends_on`, and in the
/// operation name sent to the subgraph. Not its position in the plan, that's what the schedule
/// counts in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FetchId(pub u32);

impl FetchId {
    /// The id as an index, for arrays sized by ids.
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

impl Display for FetchId {
    fn fmt(&self, f: &mut FmtFormatter<'_>) -> FmtResult {
        self.0.fmt(f)
    }
}

mod prepare;

pub mod planning {
    pub use super::*;
    pub type QueryPlan = super::QueryPlan<Planning>;
    pub type PlanNode = super::PlanNode<Planning>;
    pub type FetchNode = super::FetchNode<Planning>;
    pub type BatchFetchNode = super::BatchFetchNode<Planning>;
    pub type FlattenNode = super::FlattenNode<Planning>;
    pub type SequenceNode = super::SequenceNode<Planning>;
    pub type ParallelNode = super::ParallelNode<Planning>;
    pub type SubscriptionNode = super::SubscriptionNode<Planning>;
    pub type DeferNode = super::DeferNode<Planning>;
    pub type DeferPrimary = super::DeferPrimary<Planning>;
    pub type DeferredNode = super::DeferredNode<Planning>;
}

mod path;
pub use path::{FlattenNodePath, MergePaths, PathSegment, ResponsePathRef, TypeCondition};
mod conditions;
pub mod defer;
mod typename;
use crate::query_planner::ast::defer::{DeferId, DeferPart};
pub(crate) use conditions::RunsWhen;
pub use conditions::{any_of, display_run_if, run_if_in, ConditionGroup};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::{Display, Formatter as FmtFormatter, Result as FmtResult},
    hash::{Hash, Hasher},
};
use xxhash_rust::xxh3::Xxh3;

// Only serialized, to show it. A plan read back from JSON wouldn't have its schedule.
#[derive(Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
// Why `[serde(bound = "")]` ?
// `S` only tracks the plan state. Only `S::Operation` is serialized.
// Do not require the marker types themselves to implement Serialize or Deserialize.
#[serde(bound = "")]
pub struct QueryPlan<S: PlanState = Executable> {
    pub kind: &'static str, // "QueryPlan"
    /// Private like `schedule`: a plan is only made in this module, so the two always match.
    #[serde(skip_serializing_if = "Option::is_none")]
    node: Option<PlanNode<S>>,
    /// What each fetch of `node` waits for, worked out once with the plan.
    #[serde(skip)]
    schedule: PlanSchedule,
    /// Each fetch that runs mutation fields, by its position among the plan's fetches, with the
    /// response keys of the root fields it writes. Empty for any other plan.
    #[serde(skip)]
    mutation_fields: Vec<(u32, Box<[String]>)>,
}

impl QueryPlan<Planning> {
    /// A plan with `node`, and the schedule its fetches run on. Fails when a fetch depends on one
    /// that doesn't come before it in the plan.
    pub fn new(node: Option<PlanNode<Planning>>) -> Result<Self, QueryPlanError> {
        let schedule = PlanSchedule::new(node.as_ref())?;
        Ok(Self::with_schedule(node, schedule))
    }

    /// The plan, checked against the `@defer` parts its fetches are for, see
    /// [`dependencies::check_fetches_of_parts`]. The planner doesn't know how the parts nest.
    pub fn with_defer_parts(self, parts: &[DeferPart]) -> Result<Self, QueryPlanError> {
        dependencies::check_fetches_of_parts(self.node.as_ref(), parts)?;
        Ok(self)
    }
}

impl<S: PlanState> QueryPlan<S> {
    /// A plan with nothing to fetch.
    pub fn empty() -> Self {
        Self::with_schedule(None, PlanSchedule::default())
    }

    /// A plan with a schedule that's already worked out for `node`. Private, anything outside
    /// this module could hand it a schedule that doesn't fit.
    fn with_schedule(node: Option<PlanNode<S>>, schedule: PlanSchedule) -> Self {
        Self {
            kind: QUERY_PLAN_KIND,
            node,
            schedule,
            mutation_fields: Vec::new(),
        }
    }

    /// A plan for tests, with a schedule made by hand.
    #[cfg(test)]
    pub(crate) fn with_schedule_for_tests(
        node: Option<PlanNode<S>>,
        schedule: PlanSchedule,
    ) -> Self {
        Self::with_schedule(node, schedule)
    }

    pub fn node(&self) -> Option<&PlanNode<S>> {
        self.node.as_ref()
    }

    pub fn into_node(self) -> Option<PlanNode<S>> {
        self.node
    }

    /// What each fetch of the plan waits for, the fetches counted in the order
    /// [`dependencies::plan_fetches`] lists them.
    pub fn schedule(&self) -> &PlanSchedule {
        &self.schedule
    }

    /// The response keys of the mutation fields the `index`th fetch runs, the fetches counted
    /// like in [`Self::schedule`]. `None` for a fetch that runs none.
    pub fn mutation_fields(&self, index: usize) -> Option<&[String]> {
        self.mutation_fields
            .iter()
            .find(|(fetch, _)| *fetch as usize == index)
            .map(|(_, keys)| &**keys)
    }

    /// For a subscription plan, its subscription fetch and the plan that runs on each event: the
    /// fetches after the subscription one, which comes first, so they keep their schedule.
    pub fn split_subscription(&self) -> Option<(&SubscriptionNode<S>, QueryPlan<S>)> {
        let (subscription, rest) = match self.node.as_ref()? {
            PlanNode::Subscription(subscription) => (subscription, &[][..]),
            PlanNode::Sequence(sequence) => match sequence.nodes.split_first()? {
                (PlanNode::Subscription(subscription), rest) => (subscription, rest),
                _ => return None,
            },
            _ => return None,
        };
        let node = match rest {
            [] => None,
            [node] => Some(node.clone()),
            nodes => Some(PlanNode::Sequence(SequenceNode {
                nodes: nodes.to_vec(),
            })),
        };
        let rest = Self::with_schedule(node, self.schedule.after_first_fetch());
        Some((subscription.as_ref(), rest))
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "kind")]
#[serde(bound = "")]
pub enum PlanNode<S: PlanState = Executable> {
    Fetch(Box<FetchNode<S>>),
    BatchFetch(Box<BatchFetchNode<S>>),
    Sequence(SequenceNode<S>),
    Parallel(ParallelNode<S>),
    Flatten(FlattenNode<S>),
    Subscription(Box<SubscriptionNode<S>>),
    Defer(Box<DeferNode<S>>),
}

impl<S: PlanState> PlanNode<S> {
    pub fn as_batch_fetch(&self) -> Option<&BatchFetchNode<S>> {
        match self {
            PlanNode::BatchFetch(node) => Some(node),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(bound = "")]
pub struct FetchNode<S: PlanState = Executable> {
    // shown in `Defer` nodes only, `depends` points at it, see `defer::WithIds`
    #[serde(skip_serializing)]
    pub id: FetchId,
    pub service_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variable_usages: Option<BTreeSet<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_kind: Option<OperationKind>,
    pub operation: S::Operation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_scalar_paths: Option<CustomScalarPaths>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requires: Option<RequiresSelectionSet>,
    #[serde(skip)]
    pub planner_requires: S::Requires,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_rewrites: Option<Vec<FetchRewrite>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_rewrites: Option<Vec<FetchRewrite>>,
    #[serde(flatten, default, skip_serializing_if = "Option::is_none")]
    pub context: Option<Box<FetchContext>>,
    /// The fetch runs when any of these holds, always when missing. It comes from the
    /// `@include`/`@skip` around the fetch and on its fields: with every field off there's
    /// nothing to ask for. Never empty, a fetch that can't ever run is left out of the plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_if: Option<Vec<ConditionGroup>>,
    /// The deferred part the fetch is for, missing for the primary part.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defer: Option<DeferId>,
    /// The fetches whose data this fetch reads, from the planner's fetch graph. Empty for a fetch
    /// that reads nothing another fetch brings, a root fetch.
    #[serde(skip)]
    pub depends_on: S::FetchIds,
    /// The fetches in `depends_on` only so this one can copy from them, see `entity_reuse`. A
    /// batch alias that can't copy leaves them out.
    #[serde(skip)]
    pub reuse_waits: S::FetchIds,
    /// Where entities this fetch asks for might already be in the response. Fetches that ask for
    /// the same thing in one wave share it.
    #[serde(skip)]
    pub entity_reuse: Option<std::sync::Arc<EntityReuse>>,
}

/// What a fetch with `@fromContext` arguments needs at execution time.
/// Boxed in plans, so all the other fetches pay only a pointer for it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FetchContext {
    #[serde(
        rename = "contextVariables",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub variables: Vec<String>,
    #[serde(rename = "contextRewrites", skip_serializing_if = "Option::is_none")]
    pub rewrites: Option<Vec<KeyRenamer>>,
}

impl FetchContext {
    /// `None` when there's nothing contextual, so plain fetches don't allocate.
    pub fn new(variables: Vec<String>, rewrites: Option<Vec<KeyRenamer>>) -> Option<Box<Self>> {
        (!variables.is_empty() || rewrites.is_some()).then(|| {
            Box::new(Self {
                variables,
                rewrites,
            })
        })
    }

    pub fn variables(context: &Option<Box<Self>>) -> &[String] {
        context.as_ref().map_or(&[], |context| &context.variables)
    }

    pub fn rewrites(context: &Option<Box<Self>>) -> Option<&[KeyRenamer]> {
        context.as_ref()?.rewrites.as_deref()
    }

    /// The variables every group of contextual argument values sends its own value for: the
    /// context variables, then the rewrite targets that aren't one of them. The planner and the
    /// executor both read it from here, so they always agree.
    pub fn group_variables(context: &Option<Box<Self>>) -> Vec<&str> {
        let mut names: Vec<&str> = Self::variables(context)
            .iter()
            .map(String::as_str)
            .collect();
        for rewrite in Self::rewrites(context).unwrap_or_default() {
            if !names.contains(&rewrite.rename_key_to.as_str()) {
                names.push(&rewrite.rename_key_to);
            }
        }
        names
    }
}

/// Places in the response, filled by earlier fetches, that hold objects of the type an entity
/// fetch resolves, with all the fields it asks for. An entity whose representation matches one
/// of those objects gets the `copy` fields copied from it, instead of going to the subgraph.
#[derive(Debug, Clone)]
pub struct EntityReuse {
    pub sources: Vec<FlattenNodePath>,
    pub copy: RequiresSelectionSet,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(bound = "")]
pub struct BatchFetchNode<S: PlanState = Executable> {
    #[serde(skip_serializing)]
    pub id: FetchId,
    pub service_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variable_usages: Option<BTreeSet<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_kind: Option<OperationKind>,
    pub operation: S::Operation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_scalar_paths: Option<CustomScalarPaths>,
    pub entity_batch: EntityBatch,
    /// The deferred part the batch is for, missing for the primary part. Every alias is for it,
    /// fetches of different parts aren't batched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defer: Option<DeferId>,
    /// What the merged fetches waited for, without the merged fetches themselves.
    #[serde(skip)]
    pub depends_on: S::FetchIds,
    /// Every fetch merged into this batch, `id` is only the first of them. A fetch that depends
    /// on any of them depends on the batch.
    #[serde(skip)]
    pub completes: S::FetchIds,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CustomScalarPaths {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub children: BTreeMap<String, CustomScalarPaths>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub terminal: bool,
    /// Set on the paths of a context-aliased request, where every key here has a group number
    /// added, so `_entities_3` reads the paths of `_entities`
    #[serde(skip)]
    pub group_suffixed: bool,
}

impl CustomScalarPaths {
    /// The paths under `key`.
    pub fn child(&self, key: &str) -> Option<&Self> {
        let key = if self.group_suffixed {
            split_group(key)?.0
        } else {
            key
        };
        self.children.get(key)
    }

    pub fn insert_path<I, S>(&mut self, path: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut node = self;
        for segment in path {
            node = node
                .children
                .entry(segment.as_ref().to_string())
                .or_default();
        }
        node.terminal = true;
    }

    pub fn is_empty(&self) -> bool {
        !self.terminal && self.children.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct CustomScalarPathState {
    children: BTreeMap<String, CustomScalarPathState>,
    custom_scalar_seen: bool,
    standard_scalar_seen: bool,
}

impl CustomScalarPathState {
    /// The state under `key`, made the first time it's asked for. The key is only copied then.
    fn child(&mut self, key: &str) -> &mut Self {
        if !self.children.contains_key(key) {
            self.children.insert(key.to_string(), Self::default());
        }
        self.children
            .get_mut(key)
            .expect("the child was just made if it wasn't there")
    }

    fn into_custom_scalar_paths(self) -> Option<CustomScalarPaths> {
        let mut children = BTreeMap::new();

        for (key, child) in self.children {
            if let Some(paths) = child.into_custom_scalar_paths() {
                children.insert(key, paths);
            }
        }

        let terminal = self.custom_scalar_seen && !self.standard_scalar_seen && children.is_empty();
        let paths = CustomScalarPaths {
            children,
            terminal,
            group_suffixed: false,
        };

        (!paths.is_empty()).then_some(paths)
    }
}

/// Marks what `selections` read under `node`, the state at their spot in the response.
/// `fragments` are the document's, for its fragment spreads.
fn collect_custom_scalar_path_state(
    node: &mut CustomScalarPathState,
    parent_type_name: &str,
    selections: &SelectionSet,
    fragments: &[FragmentDefinition],
    supergraph: &SupergraphState,
) {
    let Some(parent_def) = supergraph.definitions.get(parent_type_name) else {
        return;
    };

    let parent_fields = parent_def.fields();

    for item in &selections.items {
        match item {
            SelectionItem::Field(field) => {
                let Some(field_def) = parent_fields.get(&field.name) else {
                    continue;
                };

                let field_type_name = field_def.field_type.inner_type();
                let child = node.child(field.selection_identifier());

                if supergraph.is_custom_scalar_type(field_type_name) {
                    child.custom_scalar_seen = true;
                } else {
                    child.standard_scalar_seen = true;

                    if !field.selections.is_empty() {
                        collect_custom_scalar_path_state(
                            child,
                            field_type_name,
                            &field.selections,
                            fragments,
                            supergraph,
                        );
                    }
                }
            }
            SelectionItem::InlineFragment(fragment) => {
                collect_custom_scalar_path_state(
                    node,
                    &fragment.type_condition,
                    &fragment.selections,
                    fragments,
                    supergraph,
                );
            }
            SelectionItem::FragmentSpread(name) => {
                if let Some(fragment) = fragments.iter().find(|f| f.name == *name) {
                    collect_custom_scalar_path_state(
                        node,
                        &fragment.type_condition,
                        &fragment.selection_set,
                        fragments,
                        supergraph,
                    );
                }
            }
        }
    }
}

fn custom_scalar_paths_from_fetch_output(
    output: &FetchStepSelections,
    supergraph: &SupergraphState,
    entities_root_key: Option<&str>,
) -> Option<CustomScalarPaths> {
    let mut state = CustomScalarPathState::default();

    for (type_name, selection_set) in output.iter_selections() {
        let node = match entities_root_key {
            Some(root) => state.child(root),
            None => &mut state,
        };
        collect_custom_scalar_path_state(node, type_name, selection_set, &[], supergraph);
    }

    state.into_custom_scalar_paths()
}

/// A dedicated function to produce custom scalar paths based on a `_entities` selection set.
///
/// Why? The regular `custom_scalar_paths_for_type_selection` requires a starting type name,
/// which is not available for `_entities` selections.
///
/// The entity calls are always built from top-level `... on Type` fragments,
/// so the starting type name is not needed.
///
/// Each fragment is visited using its own type condition.
pub fn custom_scalar_paths_for_entities_selection(
    selection_set: &SelectionSet,
    supergraph: &SupergraphState,
) -> Option<CustomScalarPaths> {
    let mut state = CustomScalarPathState::default();

    for item in &selection_set.items {
        if let SelectionItem::InlineFragment(fragment) = item {
            collect_custom_scalar_path_state(
                &mut state,
                &fragment.type_condition,
                &fragment.selections,
                &[],
                supergraph,
            );
        }
    }

    state.into_custom_scalar_paths()
}

/// The custom scalar paths of a whole written-out `document`, fragments included. A root fetch
/// starts at `root_type_name`; without one, each root field is an `_entities` call, read through
/// the type conditions of its fragments.
pub fn custom_scalar_paths_for_document(
    document: &Document,
    root_type_name: Option<&str>,
    supergraph: &SupergraphState,
) -> Option<CustomScalarPaths> {
    let mut state = CustomScalarPathState::default();
    let (selections, fragments) = (&document.operation.selection_set, &document.fragments);
    if let Some(root) = root_type_name {
        collect_custom_scalar_path_state(&mut state, root, selections, fragments, supergraph);
        return state.into_custom_scalar_paths();
    }
    for item in &selections.items {
        let SelectionItem::Field(field) = item else {
            continue;
        };
        let node = state.child(field.selection_identifier());
        // `_Entity`-like position, every item is a typed fragment or a spread
        for item in &field.selections.items {
            let (type_name, set) = match item {
                SelectionItem::InlineFragment(f) => (&f.type_condition, &f.selections),
                SelectionItem::FragmentSpread(name) => {
                    match fragments.iter().find(|f| f.name == *name) {
                        Some(f) => (&f.type_condition, &f.selection_set),
                        None => continue,
                    }
                }
                SelectionItem::Field(_) => continue,
            };
            collect_custom_scalar_path_state(node, type_name, set, fragments, supergraph);
        }
    }
    state.into_custom_scalar_paths()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntityBatch {
    pub aliases: Vec<EntityBatchAlias>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EntityBatchAlias {
    pub alias: String,
    pub representations_variable_name: String,
    #[serde(rename = "paths")]
    pub merge_paths: MergePaths,
    pub requires: RequiresSelectionSet,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_rewrites: Option<Vec<FetchRewrite>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_rewrites: Option<Vec<FetchRewrite>>,
    #[serde(flatten, default, skip_serializing_if = "Option::is_none")]
    pub context: Option<Box<FetchContext>>,
    /// Like `FetchNode::run_if`, an alias that's off sends no representations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_if: Option<Vec<ConditionGroup>>,
    /// Where entities this alias asks for might already be in the response.
    #[serde(skip)]
    pub entity_reuse: Option<std::sync::Arc<EntityReuse>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(bound = "")]
pub struct FlattenNode<S: PlanState = Executable> {
    pub path: FlattenNodePath,
    pub node: Box<PlanNode<S>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct SequenceNode<S: PlanState = Executable> {
    pub nodes: Vec<PlanNode<S>>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct ParallelNode<S: PlanState = Executable> {
    pub nodes: Vec<PlanNode<S>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub struct KeyRenamer {
    pub path: Vec<FetchNodePathSegment>,
    pub rename_key_to: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash)]
pub enum FetchNodePathSegment {
    Parent,
    Key(String),
    TypenameEquals(BTreeSet<String>),
}

impl FetchNodePathSegment {
    pub fn typename_equals_from_type(type_name: String) -> Self {
        Self::TypenameEquals(BTreeSet::from_iter([type_name]))
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash)]
pub enum FetchRewrite {
    ValueSetter(ValueSetter),
    KeyRenamer(KeyRenamer),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub struct ValueSetter {
    pub path: Vec<FetchNodePathSegment>,
    pub set_value_to: String,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
#[serde(bound = "")]
pub struct DeferNode<S: PlanState = Executable> {
    pub primary: DeferPrimary<S>,
    pub deferred: Vec<DeferredNode<S>>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(bound = "")]
pub struct DeferPrimary<S: PlanState = Executable> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subselection: Option<String>,
    // with fetch ids, `depends` points at them
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "defer::with_ids"
    )]
    pub node: Option<Box<PlanNode<S>>>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
#[serde(bound = "")]
pub struct DeferredNode<S: PlanState = Executable> {
    pub depends: Vec<DeferDependency>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub query_path: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subselection: Option<String>,
    // with fetch ids, `depends` points at them
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "defer::with_ids"
    )]
    pub node: Option<Box<PlanNode<S>>>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DeferDependency {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub defer_label: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
#[serde(bound = "")]
pub struct SubscriptionNode<S: PlanState = Executable> {
    // A subscription node can only really have a primary fetch node.
    pub primary: FetchNode<S>,
}

impl<S: PlanState> PlanNode<S> {
    pub fn into_nodes(self) -> Vec<PlanNode<S>> {
        match self {
            PlanNode::Sequence(node) => node.nodes,
            PlanNode::Parallel(node) => node.nodes,
            other => vec![other],
        }
    }

    pub fn sequence(mut nodes: Vec<PlanNode<S>>) -> PlanNode<S> {
        if nodes.len() == 1 {
            nodes.remove(0)
        } else {
            PlanNode::Sequence(SequenceNode { nodes })
        }
    }

    pub fn parallel(mut nodes: Vec<PlanNode<S>>) -> PlanNode<S> {
        if nodes.len() == 1 {
            nodes.remove(0)
        } else {
            PlanNode::Parallel(ParallelNode { nodes })
        }
    }
}

fn create_input_selection_set(input_selections: &FetchStepSelections) -> SelectionSet {
    let selection_set = input_selections.to_non_root_selection_set();

    selection_set.strip_for_plan_input()
}

fn create_output_operation(
    step: &FetchStepData,
    supergraph: &SupergraphState,
) -> OperationDefinition {
    let mut variables = vec![representations_variable("representations".to_string())];

    if let Some(additional_vars) = &step.variable_definitions {
        variables.extend(additional_vars.clone());
    }

    let mut selections = step.output.to_non_root_selection_set();
    typename::add_typename_for_projection_to_entities(&mut selections, supergraph);

    OperationDefinition {
        name: None,
        operation_kind: Some(OperationKind::Query),
        variable_definitions: Some(variables),
        selection_set: SelectionSet {
            items: vec![SelectionItem::Field(entities_field(
                None,
                "representations".to_string(),
                selections,
            ))],
        },
    }
}

/// `$name: [_Any!]!`, the objects an entity call sends.
pub(crate) fn representations_variable(name: String) -> VariableDefinition {
    VariableDefinition {
        name,
        variable_type: TypeNode::NonNull(Box::new(TypeNode::List(Box::new(TypeNode::NonNull(
            Box::new(TypeNode::Named("_Any".to_string())),
        ))))),
        default_value: None,
    }
}

/// `alias: _entities(representations: $variable) { selections }`
pub(crate) fn entities_field(
    alias: Option<String>,
    variable: String,
    selections: SelectionSet,
) -> FieldSelection {
    FieldSelection {
        name: "_entities".to_string(),
        selections,
        alias,
        arguments: Some(("representations".to_string(), Value::Variable(variable)).into()),
        skip_if: None,
        include_if: None,
        omit_from_response: false,
    }
}

/// Writes out the operations of the fetches that are still drafts, see
/// `PlanningFetchOperation::draft`: the ones that didn't get batched.
pub(crate) fn finish_drafts(
    node: &mut PlanNode<Planning>,
    supergraph: &SupergraphState,
) -> Result<(), QueryPlanError> {
    match node {
        PlanNode::Fetch(fetch) => finish_draft(fetch, supergraph)?,
        PlanNode::Flatten(flatten) => finish_drafts(&mut flatten.node, supergraph)?,
        PlanNode::Sequence(SequenceNode { nodes }) | PlanNode::Parallel(ParallelNode { nodes }) => {
            for node in nodes {
                finish_drafts(node, supergraph)?;
            }
        }
        PlanNode::Subscription(subscription) => {
            finish_draft(&mut subscription.primary, supergraph)?
        }
        PlanNode::BatchFetch(_) => {}
        PlanNode::Defer(defer) => {
            let nodes = defer
                .primary
                .node
                .iter_mut()
                .chain(defer.deferred.iter_mut().filter_map(|d| d.node.as_mut()));
            for node in nodes {
                finish_drafts(node, supergraph)?;
            }
        }
    }
    Ok(())
}

fn finish_draft(
    fetch: &mut FetchNode<Planning>,
    supergraph: &SupergraphState,
) -> Result<(), QueryPlanError> {
    if !fetch.operation.is_draft() {
        return Ok(());
    }
    let operation = std::mem::replace(
        &mut fetch.operation.document.operation,
        OperationDefinition {
            name: None,
            operation_kind: None,
            selection_set: SelectionSet::default(),
            variable_definitions: None,
        },
    );
    fetch.operation = PlanningFetchOperation::from_anonymous_operation(minify(
        operation,
        supergraph,
        &fetch.service_name,
    )?);
    Ok(())
}

/// `minify_operation`, failing as a planning error.
fn minify(
    operation: OperationDefinition,
    supergraph: &SupergraphState,
    subgraph: &str,
) -> Result<Document, QueryPlanError> {
    minify_operation(operation, supergraph, Some(subgraph)).map_err(|error| {
        QueryPlanError::Internal(format!("Failed to minify an operation: {error}"))
    })
}

impl FetchNode<Planning> {
    /// `depends_on` is the fetches whose data it reads, see [`FetchNode::depends_on`].
    pub fn from_fetch_step(
        step: &FetchStepData,
        supergraph: &SupergraphState,
        options: &QueryPlannerOptions,
        depends_on: FetchIdList,
    ) -> Result<Self, QueryPlanError> {
        let context = FetchContext::new(
            step.context_variable_definitions
                .iter()
                .map(|var| var.name.clone())
                .collect(),
            step.context_rewrites.clone(),
        );
        // what differs between an entity call and a root fetch
        let (operation_kind, operation, custom_scalar_paths, planner_requires) = match step.kind {
            FetchStepKind::Entity => {
                let planner_requires = create_input_selection_set(&step.input);
                let operation = create_output_operation(step, supergraph);
                // written out once batching is done, see `finish_drafts`. One with contextual
                // arguments is never batched, and gets its groups from the written-out one.
                let mut operation = if step.context_variable_definitions.is_empty() {
                    PlanningFetchOperation::draft(operation)
                } else {
                    PlanningFetchOperation::from_anonymous_operation(minify(
                        operation,
                        supergraph,
                        &step.service_name.0,
                    )?)
                };
                let custom_scalar_paths = custom_scalar_paths_from_fetch_output(
                    &step.output,
                    supergraph,
                    Some("_entities"),
                );
                if !step.context_variable_definitions.is_empty()
                    && !step
                        .context_variable_definitions
                        .iter()
                        .any(|variable| variable.variable_type.is_non_null())
                {
                    // one alias per group of contextual argument values, each with its own
                    // representations and context values
                    let group_variables = FetchContext::group_variables(&context)
                        .into_iter()
                        .chain(["representations"])
                        .map(str::to_string)
                        .collect();
                    operation.operation.set_max_context_groups(
                        options.max_aliases_per_request(&step.service_name.0),
                        group_variables,
                        custom_scalar_paths.as_ref(),
                    );
                }
                (
                    OperationKind::Query,
                    operation,
                    custom_scalar_paths,
                    Some(planner_requires),
                )
            }
            FetchStepKind::Root => {
                let root_type_name = supergraph.expect_root_type_name(Some(&step.operation_kind));
                let mut selection_set = step.output.to_root_selection_set(root_type_name);
                typename::add_typename_for_projection(
                    &mut selection_set,
                    root_type_name,
                    supergraph,
                );
                let operation_def = OperationDefinition {
                    name: None,
                    operation_kind: Some(step.operation_kind.clone()),
                    selection_set,
                    variable_definitions: step.variable_definitions.clone(),
                };
                let document = minify(operation_def, supergraph, &step.service_name.0)?;
                (
                    step.operation_kind.clone(),
                    PlanningFetchOperation::from_anonymous_operation(document),
                    custom_scalar_paths_from_fetch_output(&step.output, supergraph, None),
                    None,
                )
            }
        };
        Ok(FetchNode {
            id: step.id,
            service_name: step.service_name.0.clone(),
            variable_usages: step.variable_usages.clone(),
            operation_kind: Some(operation_kind),
            operation,
            custom_scalar_paths,
            requires: planner_requires.as_ref().map(RequiresSelectionSet::from),
            planner_requires: planner_requires.map(Box::new),
            input_rewrites: step.input_rewrites.clone(),
            output_rewrites: step.output_rewrites.clone(),
            context,
            run_if: None,
            defer: step.defer,
            depends_on,
            reuse_waits: FetchIdList::new(),
            entity_reuse: None,
        })
    }
}

/// When `step` runs: when the `@include`/`@skip` around it hold and any of its fields is asked
/// for. The step has the innermost condition, its path has the ones around it, and the fields can
/// have their own, like `details @include(if: $d)` and `inventory @include(if: $i)`. `gated_by`
/// has the rest, the ones it counted on a step above for.
pub(crate) fn step_runs_when(step: &FetchStepData) -> RunsWhen {
    let path_conditions = || {
        step.response_path
            .conditions()
            .chain(step.condition.as_ref())
            .chain(&step.gated_by)
    };
    // conditions that can't all hold, it never runs
    let Some(around) = ConditionGroup::new(
        path_conditions()
            .filter_map(Condition::to_include_if)
            .collect(),
        path_conditions()
            .filter_map(Condition::to_skip_if)
            .collect(),
    ) else {
        return RunsWhen::Never;
    };
    match conditions::run_if(
        &around,
        step.output
            .iter_selections()
            .map(|(_, selections)| selections),
    ) {
        None => RunsWhen::Always,
        // no field can ever be asked for
        Some(groups) if groups.is_empty() => RunsWhen::Never,
        Some(groups) => RunsWhen::When(groups),
    }
}

impl PlanNode<Planning> {
    /// `depends_on` is the fetches whose data it reads, see [`FetchNode::depends_on`].
    pub fn from_fetch_step(
        step: &FetchStepData,
        supergraph: &SupergraphState,
        options: &QueryPlannerOptions,
        depends_on: FetchIdList,
    ) -> Result<Option<Self>, QueryPlanError> {
        let mut fetch = FetchNode::from_fetch_step(step, supergraph, options, depends_on)?;

        if !matches!(fetch.operation_kind, Some(OperationKind::Subscription)) {
            fetch.run_if = match step_runs_when(step) {
                RunsWhen::Never => return Ok(None),
                RunsWhen::Always => None,
                RunsWhen::When(groups) => Some(groups),
            };
        }

        Ok(Some(if !step.response_path.is_empty() {
            PlanNode::Flatten(FlattenNode {
                path: step.response_path.clone().into(),
                node: Box::new(PlanNode::Fetch(Box::new(fetch))),
            })
        } else if matches!(fetch.operation_kind, Some(OperationKind::Subscription)) {
            PlanNode::Subscription(Box::new(SubscriptionNode { primary: fetch }))
        } else {
            PlanNode::Fetch(Box::new(fetch))
        }))
    }
}

impl<S: PlanState> Display for QueryPlan<S> {
    fn fmt(&self, f: &mut FmtFormatter<'_>) -> FmtResult {
        self.pretty_fmt(f, 0)
    }
}

impl<S: PlanState> Display for PlanNode<S> {
    fn fmt(&self, f: &mut FmtFormatter<'_>) -> FmtResult {
        self.pretty_fmt(f, 0)
    }
}

impl<S: PlanState> Display for FetchNode<S> {
    fn fmt(&self, f: &mut FmtFormatter<'_>) -> FmtResult {
        self.pretty_fmt(f, 0)
    }
}

impl<S: PlanState> Display for BatchFetchNode<S> {
    fn fmt(&self, f: &mut FmtFormatter<'_>) -> FmtResult {
        self.pretty_fmt(f, 0)
    }
}

impl<S: PlanState> Display for FlattenNode<S> {
    fn fmt(&self, f: &mut FmtFormatter<'_>) -> FmtResult {
        self.pretty_fmt(f, 0)
    }
}

impl<S: PlanState> Display for SubscriptionNode<S> {
    fn fmt(&self, f: &mut FmtFormatter<'_>) -> FmtResult {
        self.pretty_fmt(f, 0)
    }
}

impl<S: PlanState> PrettyDisplay for QueryPlan<S> {
    fn pretty_fmt(&self, f: &mut FmtFormatter<'_>, depth: usize) -> FmtResult {
        let indent = get_indent(depth);
        writeln!(f, "{indent}QueryPlan {{",)?;
        if let Some(node) = &self.node {
            node.pretty_fmt(f, depth + 1)?;
        } else {
            writeln!(f, "{indent}  None,")?;
        }
        writeln!(f, "{indent}}},")?;
        Ok(())
    }
}

/// `pretty_fmt` with fetch ids when `ids` is set. A `Defer` node sets it for what's in it, its
/// `depends` point at the ids.
trait PlanFmt {
    fn plan_fmt(&self, f: &mut FmtFormatter<'_>, depth: usize, ids: bool) -> FmtResult;
}

/// Outside a `Defer` node, without fetch ids.
macro_rules! pretty_without_ids {
    ($($node:ident),*) => {$(
        impl<S: PlanState> PrettyDisplay for $node<S> {
            fn pretty_fmt(&self, f: &mut FmtFormatter<'_>, depth: usize) -> FmtResult {
                self.plan_fmt(f, depth, false)
            }
        }
    )*};
}

pretty_without_ids!(
    PlanNode,
    FetchNode,
    BatchFetchNode,
    FlattenNode,
    SequenceNode,
    ParallelNode,
    SubscriptionNode,
    DeferNode
);

impl<S: PlanState> PlanFmt for FetchNode<S> {
    fn plan_fmt(&self, f: &mut FmtFormatter<'_>, depth: usize, ids: bool) -> FmtResult {
        let indent = get_indent(depth);
        write!(f, "{indent}Fetch(service: \"{}\"", self.service_name)?;
        if ids {
            write!(f, ", id: {}", self.id)?;
        }
        if let Some(part) = self.defer {
            write!(f, ", defer: {part}")?;
        }
        match &self.run_if {
            None => writeln!(f, ") {{")?,
            Some(run_if) => writeln!(f, ", if: {}) {{", display_run_if(run_if))?,
        }
        if let Some(requires) = &self.requires {
            writeln!(f, "{indent}  {{")?;
            requires.pretty_fmt(f, depth + 2)?;
            writeln!(f, "{indent}  }} =>")?;
        }
        self.operation.pretty_fmt(f, depth)?;
        writeln!(f, "{indent}}},")?;

        Ok(())
    }
}

impl<S: PlanState> PlanFmt for BatchFetchNode<S> {
    fn plan_fmt(&self, f: &mut FmtFormatter<'_>, depth: usize, ids: bool) -> FmtResult {
        let indent = get_indent(depth);
        write!(f, "{indent}BatchFetch(service: \"{}\"", self.service_name)?;
        if ids {
            write!(f, ", id: {}", self.id)?;
        }
        if let Some(part) = self.defer {
            write!(f, ", defer: {part}")?;
        }
        writeln!(f, ") {{")?;
        writeln!(f, "{indent}  {{")?;
        for alias in &self.entity_batch.aliases {
            match &alias.run_if {
                None => writeln!(f, "{indent}    {} {{", alias.alias)?,
                Some(run_if) => writeln!(
                    f,
                    "{indent}    {}(if: {}) {{",
                    alias.alias,
                    display_run_if(run_if)
                )?,
            }
            writeln!(f, "{indent}      paths: [")?;
            for merge_path in alias.merge_paths.iter() {
                writeln!(f, "{indent}        \"{}\"", merge_path)?;
            }
            writeln!(f, "{indent}      ]")?;
            writeln!(f, "{indent}      {{")?;
            alias.requires.pretty_fmt(f, depth + 4)?;
            writeln!(f, "{indent}      }}")?;
            writeln!(f, "{indent}    }}")?;
        }
        writeln!(f, "{indent}  }}")?;
        self.operation.pretty_fmt(f, depth)?;
        writeln!(f, "{indent}}},")?;

        Ok(())
    }
}

impl<S: PlanState> PlanFmt for FlattenNode<S> {
    fn plan_fmt(&self, f: &mut FmtFormatter<'_>, depth: usize, ids: bool) -> FmtResult {
        let indent = get_indent(depth);

        writeln!(f, "{indent}Flatten(path: \"{}\") {{", self.path)?;
        self.node.plan_fmt(f, depth + 1, ids)?;
        writeln!(f, "{indent}}},")?;

        Ok(())
    }
}

impl<S: PlanState> PlanFmt for SequenceNode<S> {
    fn plan_fmt(&self, f: &mut FmtFormatter<'_>, depth: usize, ids: bool) -> FmtResult {
        let indent = get_indent(depth);
        writeln!(f, "{indent}Sequence {{")?;
        for node in &self.nodes {
            node.plan_fmt(f, depth + 1, ids)?;
        }
        writeln!(f, "{indent}}},")?;
        Ok(())
    }
}

impl<S: PlanState> PlanFmt for ParallelNode<S> {
    fn plan_fmt(&self, f: &mut FmtFormatter<'_>, depth: usize, ids: bool) -> FmtResult {
        let indent = get_indent(depth);
        writeln!(f, "{indent}Parallel {{")?;
        for node in &self.nodes {
            node.plan_fmt(f, depth + 1, ids)?;
        }
        writeln!(f, "{indent}}},")?;
        Ok(())
    }
}

impl<S: PlanState> PlanFmt for SubscriptionNode<S> {
    fn plan_fmt(&self, f: &mut FmtFormatter<'_>, depth: usize, ids: bool) -> FmtResult {
        let indent = get_indent(depth);
        writeln!(f, "{indent}Subscription {{")?;
        self.primary.plan_fmt(f, depth + 1, ids)?;
        writeln!(f, "{indent}}},")?;
        Ok(())
    }
}

impl<S: PlanState> PlanFmt for PlanNode<S> {
    fn plan_fmt(&self, f: &mut FmtFormatter<'_>, depth: usize, ids: bool) -> FmtResult {
        match self {
            PlanNode::Fetch(node) => node.plan_fmt(f, depth, ids),
            PlanNode::BatchFetch(node) => node.plan_fmt(f, depth, ids),
            PlanNode::Flatten(node) => node.plan_fmt(f, depth, ids),
            PlanNode::Sequence(node) => node.plan_fmt(f, depth, ids),
            PlanNode::Parallel(node) => node.plan_fmt(f, depth, ids),
            PlanNode::Subscription(node) => node.plan_fmt(f, depth, ids),
            PlanNode::Defer(node) => node.plan_fmt(f, depth, ids),
        }
    }
}

pub fn hash_minified_query(minified_query: &str) -> u64 {
    let mut hasher = Xxh3::new();
    minified_query.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use crate::query_planner::{
        planner::fetch::selections::FetchStepSelections, state::supergraph_state::SupergraphState,
        utils::parsing::parse_schema,
    };

    use super::{custom_scalar_paths_from_fetch_output, SelectionSet};

    fn selection_set_for_field(field_name: &str) -> SelectionSet {
        let selection = format!("{{ {field_name} }}");

        graphql_tools::parser::parse_query(&selection)
            .unwrap()
            .into_static()
            .definitions
            .into_iter()
            .find_map(|definition| match definition {
                graphql_tools::parser::query::Definition::Operation(
                    graphql_tools::parser::query::OperationDefinition::SelectionSet(selection_set),
                ) => Some(selection_set.into()),
                _ => None,
            })
            .expect("selection set")
    }

    #[test]
    fn custom_scalar_paths_do_not_mark_custom_scalar_vs_builtin_scalar_collision() {
        let schema = parse_schema(
            r#"
            scalar JSONBlob

            type TypeA {
              meta: JSONBlob
            }

            type TypeB {
              meta: String
            }

            type Query {
              root: String
            }
            "#,
        );
        let supergraph = SupergraphState::new(&schema);

        let mut output = FetchStepSelections::new_empty();
        output.declare_known_type("TypeA");
        output.declare_known_type("TypeB");
        *output.selections_for_definition_mut("TypeA").unwrap() = selection_set_for_field("meta");
        *output.selections_for_definition_mut("TypeB").unwrap() = selection_set_for_field("meta");

        let paths = custom_scalar_paths_from_fetch_output(&output, &supergraph, Some("_entities"));

        assert!(
            paths.is_none(),
            "custom-scalar vs built-in-scalar collision must not emit a terminal custom scalar path"
        );
    }
}

#[cfg(test)]
#[cfg(target_pointer_width = "64")]
mod stored_size_tests {
    use super::*;
    use std::mem::size_of;

    #[test]
    fn stored_sizes_stay_small() {
        for (name, actual, expected) in [
            ("PlanNode", size_of::<PlanNode>(), 32),
            // `run_if` is an `Option<Vec<_>>`, `entity_reuse` an `Option<Arc<_>>`. Executable nodes
            // keep no dependency ids, the plan's schedule has them by position. `defer` is an
            // `Option<DeferId>`
            // +16 B for the operation's cached APQ hash
            ("FetchNode", size_of::<FetchNode>(), 296),
            ("BatchFetchNode", size_of::<BatchFetchNode>(), 192),
            (
                "SubgraphFetchOperation",
                size_of::<crate::query_planner::ast::operation::SubgraphFetchOperation>(),
                64,
            ),
        ] {
            assert_eq!(
                actual, expected,
                "{name} is {actual} B, expected {expected} B - cached plans hold one of these per \
                 node or per fetch, so this changes the plan cache's memory use"
            );
        }
    }
}

impl<S: PlanState> PlanFmt for DeferNode<S> {
    fn plan_fmt(&self, f: &mut FmtFormatter<'_>, depth: usize, _ids: bool) -> FmtResult {
        let indent = get_indent(depth);
        writeln!(f, "{indent}Defer {{")?;
        writeln!(f, "{indent}  Primary {{")?;
        if let Some(subselection) = &self.primary.subselection {
            writeln!(f, "{indent}    {subselection}:")?;
        }
        if let Some(node) = &self.primary.node {
            node.plan_fmt(f, depth + 2, true)?;
        }
        writeln!(f, "{indent}  }}, [")?;
        for deferred in &self.deferred {
            let depends: Vec<&str> = deferred.depends.iter().map(|d| d.id.as_str()).collect();
            write!(
                f,
                "{indent}    Deferred(depends: [{}], path: \"{}\"",
                depends.join(", "),
                deferred.query_path.join(".")
            )?;
            if let Some(label) = &deferred.label {
                write!(f, ", label: \"{label}\"")?;
            }
            writeln!(f, ") {{")?;
            if let Some(subselection) = &deferred.subselection {
                writeln!(f, "{indent}      {subselection}:")?;
            }
            if let Some(node) = &deferred.node {
                node.plan_fmt(f, depth + 3, true)?;
            }
            writeln!(f, "{indent}    }},")?;
        }
        writeln!(f, "{indent}  ]")?;
        writeln!(f, "{indent}}},")?;
        Ok(())
    }
}
