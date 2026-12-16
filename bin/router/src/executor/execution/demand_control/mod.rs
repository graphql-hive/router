pub(crate) mod merged_selection;
pub mod subgraph_response_tracker;

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use crate::config::demand_control::{
    DemandControlAbstractTypes, DemandControlActualCostMode, DemandControlDefaultCosts,
    DemandControlExposeHeadersConfig, DemandControlMode,
};
use crate::pipeline::demand_control::formula::{estimate_input_value_cost, is_input_object_typed};
use crate::query_planner::federation_spec::demand_control::CostDirective;
use crate::query_planner::{
    ast::{
        document::Document, fragment::FragmentDefinition, operation::OperationDefinition,
        selection_item::SelectionItem, selection_set::SelectionSet, value::Value as AstValue,
    },
    state::supergraph_state::{SupergraphDefinition, SupergraphState, TypeNode},
};
use crate::telemetry::{
    metrics::demand_control_metrics::{DemandControlMetricsRecorder, DemandControlResultCode},
    traces::spans::graphql::GraphQLOperationSpan,
};
use ahash::{HashMap as AHashMap, HashSet as AHashSet};
use http::HeaderValue;
use merged_selection::{
    fast_shape, group_selections, with_plain_field, FastShape, FieldRef, MergedField,
    PlainSelection, Scoped, SelectionGroups,
};
use smallvec::SmallVec;
use sonic_rs::JsonValueTrait;

use crate::executor::{
    execution::{
        demand_control::subgraph_response_tracker::SubgraphResponseCostTracker,
        plan::{ExecutionJob, VariablesMap},
    },
    headers::{plan::HeaderAggregationStrategy, response::ResponseHeaderAggregator},
    response::value::Value,
};

#[derive(Debug)]
pub struct DemandControlEvaluation {
    /// Total estimation of the cost of the operation, across all subgraphs.
    pub estimated_cost: u64,
    /// Estimated cost per subgraph.
    pub per_subgraph: Arc<BTreeMap<String, u64>>,
}

impl DemandControlEvaluation {
    pub fn estimated_cost_for_subgraph(&self, subgraph_name: &str) -> u64 {
        self.per_subgraph
            .get(subgraph_name)
            .copied()
            .unwrap_or_default()
    }
}

#[derive(Debug)]
pub struct DemandControlExecutionOperationContext {
    pub operation_max_cost: u64,
    pub expose_headers_flags: Arc<DemandControlExposeHeadersConfig>,
}

#[derive(Debug)]
pub struct DemandControlExecutionSubgraphsContext {
    pub enforcement_mode: DemandControlMode,
    /// Subgraphs whose estimated cost exceeded their per-subgraph max. The
    /// map value is the configured per-subgraph max (used when synthesising
    /// the rejection error).
    pub blocked_subgraphs: BTreeMap<String, u64>,
    /// How to handle subgraphs whose estimated cost exceeds their per-subgraph max.
    /// This is handed to the subgraph execution layer to determine whether
    /// execution is blocked or not.
    pub blocked_subgraphs_enforcement_mode: DemandControlMode,
}

impl DemandControlExecutionSubgraphsContext {
    pub fn is_subgraph_blocked(&self, subgraph_name: &str) -> bool {
        self.blocked_subgraphs.contains_key(subgraph_name)
    }
}

#[derive(Debug)]
pub struct DemandControlExecutionActualCostContext {
    pub cost_mode: DemandControlActualCostMode,
    pub cost_plan: Arc<CompiledActualCostPlan>,
    /// To price input object arguments, whose values may come from variables.
    pub supergraph: Arc<SupergraphState>,
}

#[derive(Debug)]
pub struct DemandControlExecutionContext {
    pub evaluation: DemandControlEvaluation,
    pub metrics_recorder: Option<DemandControlMetricsRecorder>,
    pub operation: DemandControlExecutionOperationContext,
    pub subgraphs: DemandControlExecutionSubgraphsContext,
    pub actual: DemandControlExecutionActualCostContext,
}

impl DemandControlExecutionContext {
    #[inline]
    pub fn report_telemetry(
        &self,
        actual: u64,
        operation_name: Option<&str>,
        operation_span: &GraphQLOperationSpan,
    ) {
        let delta = actual as i128 - self.evaluation.estimated_cost as i128;
        let delta_i64 = delta.max(i64::MIN as i128).min(i64::MAX as i128) as i64;
        let result_code = DemandControlResultCode::from_artifacts(
            self.operation.operation_max_cost,
            self.evaluation.estimated_cost,
            actual,
        );

        operation_span.record_demand_control(
            self.evaluation.estimated_cost,
            Some(actual),
            Some(delta_i64),
            &result_code,
        );

        if let Some(metrics_recorder) = &self.metrics_recorder {
            metrics_recorder.record_actual_cost(actual, &result_code, operation_name);
            metrics_recorder.record_delta(delta as f64, &result_code, operation_name);
        }
    }

    #[inline]
    pub fn calculate_actual_cost(
        &self,
        data: &Value<'_>,
        variable_values: &Option<HashMap<String, sonic_rs::Value>>,
        subgraph_response_cost_tracker: &SubgraphResponseCostTracker,
    ) -> u64 {
        match self.actual.cost_plan.as_ref() {
            CompiledActualCostPlan::BySubgraph(_) => subgraph_response_cost_tracker.total(),
            CompiledActualCostPlan::ByResponseShape(actual_response_shape_plan) => {
                estimate_actual_response_shape_cost_with_compiled_plan(
                    actual_response_shape_plan,
                    data,
                    variable_values,
                    &self.actual.supergraph,
                )
            }
        }
    }

    #[inline]
    pub fn record_subgraph_response_cost<'exec>(
        &self,
        subgraph_response_tracker: &mut SubgraphResponseCostTracker<'exec>,
        job: &ExecutionJob<'exec>,
        variables_map: &'exec Option<VariablesMap>,
    ) {
        if let CompiledActualCostPlan::BySubgraph(actual_subgraph_plans_by_fetch_hash) =
            self.actual.cost_plan.as_ref()
        {
            let fetch_step_hash = job.operation().hash;
            let response_ref = job.response_ref();

            let fetch_step_cost_actual = actual_subgraph_plans_by_fetch_hash
                .get(&fetch_step_hash)
                .map(|plan| {
                    estimate_actual_subgraph_response_cost_with_compiled_plan(
                        plan,
                        &response_ref.data,
                        variables_map,
                        &self.actual.supergraph,
                    )
                })
                .unwrap_or(0);

            subgraph_response_tracker.track(
                job.subgraph_name(),
                fetch_step_hash,
                fetch_step_cost_actual,
            );
        }
    }

    #[inline]
    pub fn apply_expose_headers(
        &self,
        response_header_aggregator: &mut ResponseHeaderAggregator,
        actual_cost: u64,
    ) {
        if let Some(header_name) = &self.operation.expose_headers_flags.actual {
            response_header_aggregator.write(
                header_name.get_header_ref(),
                &HeaderValue::from(actual_cost),
                HeaderAggregationStrategy::Last,
            );
        }

        if let Some(header_name) = &self.operation.expose_headers_flags.estimated {
            response_header_aggregator.write(
                header_name.get_header_ref(),
                &HeaderValue::from(self.evaluation.estimated_cost),
                HeaderAggregationStrategy::Last,
            );
        }

        if let Some(header_name) = &self.operation.expose_headers_flags.max {
            response_header_aggregator.write(
                header_name.get_header_ref(),
                &HeaderValue::from(self.operation.operation_max_cost),
                HeaderAggregationStrategy::Last,
            );
        }
    }
}

#[derive(Debug)]
pub enum CompiledActualCostPlan {
    BySubgraph(AHashMap<u64, CompiledSubgraphActualCostPlan>),
    ByResponseShape(CompiledResponseShapeActualCostPlan),
}

/// Marks a missing index in a `PlanNodes` table
const NONE: u32 = u32::MAX;
/// The selection set with no fields, the child of every leaf field
const EMPTY_SET: u32 = 0;

#[derive(Debug)]
pub struct CompiledSubgraphActualCostPlan {
    root: CompiledActualCostRootPlan,
    nodes: PlanNodes,
}

#[derive(Debug)]
pub struct CompiledResponseShapeActualCostPlan {
    root: u32,
    nodes: PlanNodes,
}

#[derive(Debug)]
enum CompiledActualCostRootPlan {
    /// A selection set in `PlanNodes::sets`
    SelectionSet(u32),
    /// One or more `_entities` groups, keyed by response key (field name or alias).
    /// Handles both FlattenFetch (`_entities`) and BatchFetch (`_e0: _entities`, `_e1: _entities`).
    EntityGroups(Box<[CompiledEntityGroup]>),
}

#[derive(Debug)]
struct CompiledEntityGroup {
    response_key: Box<str>,
    entity_plans_by_type: AHashMap<Box<str>, CompiledEntityTypePlan>,
}

#[derive(Debug)]
struct CompiledEntityTypePlan {
    /// Cost of the entity's own type (e.g. 1 for an Object, or whatever
    /// the type's `@cost` weight is). Charged once per entity returned by
    /// `_entities`, on top of the child selection cost.
    type_cost: u64,
    /// A selection set in `PlanNodes::sets`
    selections: u32,
}

/// A plan's selection sets and fields, in flat tables that point into each other by index. It's
/// kept for as long as its query shape is cached, so it's kept small: no allocation per node.
#[derive(Debug)]
struct PlanNodes {
    /// Every response key, each one once, fields point into it
    keys: Box<str>,
    /// `EMPTY_SET` first
    sets: Box<[SetNode]>,
    fields: Box<[FieldNode]>,
    by_type: Box<[ByType]>,
    /// `(@include(if:), @skip(if:))` of a field and the fragments around it, for each selection
    /// of it, it counts when all of one of them hold
    conditions: Box<[Conditions]>,
    /// Input object arguments of a field, priced per request as their values can be variables
    input_object_arguments: Box<[InputObjectArguments]>,
    /// `default_costs.input_object`
    input_object_cost: u64,
}

/// A field's `(@include(if:), @skip(if:))`, see `PlanNodes::conditions`
type Conditions = Box<[Box<[(Option<String>, Option<String>)]>]>;
type InputObjectArguments = Box<[(AstValue, TypeNode)]>;

#[derive(Debug, Clone, Copy)]
struct SetNode {
    /// The fields of an object of any type, or of a type `by_type` doesn't list
    fields: FieldRange,
    /// For an abstract type its fragments narrow, the fields by `__typename`, in
    /// `PlanNodes::by_type`, or `NONE`
    by_type: u32,
}

/// Fields next to each other in `PlanNodes::fields`
#[derive(Debug, Clone, Copy, Default)]
struct FieldRange {
    start: u32,
    len: u32,
}

#[derive(Debug)]
enum ByType {
    /// `abstract_types: max`, each type's fields merged
    Groups {
        /// `(type name, index in groups)`, sorted by name
        group_by_type: Box<[(Box<str>, u32)]>,
        /// Each comes on top of the set's fields
        groups: Box<[FieldRange]>,
        /// The group of a type none of them lists, in `groups`, or `NONE`
        fallback: u32,
    },
    /// `abstract_types: sum`, every fragment that applies adds its fields
    Fragments(Box<[FragmentNode]>),
}

#[derive(Debug)]
struct FragmentNode {
    /// `None` when it's the parent's own type, like
    /// `products { ... on Product @include(if: $v) { ... } }`, so it applies to every object,
    /// with or without `__typename`
    type_condition: Option<Box<str>>,
    /// An interface or a union, its possible types apply too. An object type only matches by
    /// name, so it skips that lookup.
    is_abstract: bool,
    /// A selection set in `PlanNodes::sets`
    child: u32,
    /// Its `(@include(if:), @skip(if:))` in `PlanNodes::conditions`, `NONE` when it has none
    conditions: u32,
}

#[derive(Debug)]
struct FieldNode {
    field_base_cost: u64,
    return_type_cost: u64,
    /// Its response key in `PlanNodes::keys`
    key_start: u32,
    key_len: u32,
    /// A selection set in `PlanNodes::sets`
    child: u32,
    /// In `PlanNodes::conditions`, `NONE` when it always counts
    conditions: u32,
    /// In `PlanNodes::input_object_arguments`, `NONE` without any
    input_object_arguments: u32,
    /// How many lists wrap the type, 2 for `[[Product]]`
    list_depth: u8,
}

/// `PlanNodes`, while it's compiled
struct NodesBuilder<'a> {
    keys: String,
    key_at: AHashMap<&'a str, u32>,
    sets: Vec<SetNode>,
    fields: Vec<FieldNode>,
    by_type: Vec<ByType>,
    conditions: Vec<Conditions>,
    input_object_arguments: Vec<InputObjectArguments>,
    /// Selection sets compiled under `max`, by what they're compiled from, see `SetKey`
    compiled: AHashMap<SetKey<'a>, u32>,
}

/// What a selection set compiles from: the type it's selected on, and the selection sets merged
/// into it with their conditions. Under `max`, the fields of an abstract type's groups can share
/// their sub-selections, compiled once that way.
type SetKey<'a> = (
    &'a str,
    SmallVec<[(*const SelectionSet, merged_selection::Conditions<'a>); 1]>,
);

impl<'a> NodesBuilder<'a> {
    fn new() -> Self {
        Self {
            keys: String::new(),
            key_at: AHashMap::default(),
            sets: vec![SetNode {
                fields: FieldRange::default(),
                by_type: NONE,
            }],
            fields: Vec::new(),
            by_type: Vec::new(),
            conditions: Vec::new(),
            input_object_arguments: Vec::new(),
            compiled: AHashMap::default(),
        }
    }

    fn key(&mut self, key: &'a str) -> u32 {
        if let Some(start) = self.key_at.get(key) {
            return *start;
        }
        let start = self.keys.len() as u32;
        self.keys.push_str(key);
        self.key_at.insert(key, start);
        start
    }

    fn fields(&mut self, fields: Vec<FieldNode>) -> FieldRange {
        let range = FieldRange {
            start: self.fields.len() as u32,
            len: fields.len() as u32,
        };
        self.fields.extend(fields);
        range
    }

    fn set(&mut self, fields: Vec<FieldNode>, by_type: Option<ByType>) -> u32 {
        if fields.is_empty() && by_type.is_none() {
            return EMPTY_SET;
        }
        let fields = self.fields(fields);
        let by_type = match by_type {
            Some(by_type) => {
                self.by_type.push(by_type);
                self.by_type.len() as u32 - 1
            }
            None => NONE,
        };
        self.sets.push(SetNode { fields, by_type });
        self.sets.len() as u32 - 1
    }

    fn finish(self, input_object_cost: u64) -> PlanNodes {
        PlanNodes {
            keys: self.keys.into_boxed_str(),
            sets: self.sets.into_boxed_slice(),
            fields: self.fields.into_boxed_slice(),
            by_type: self.by_type.into_boxed_slice(),
            conditions: self.conditions.into_boxed_slice(),
            input_object_arguments: self.input_object_arguments.into_boxed_slice(),
            input_object_cost,
        }
    }
}

pub fn compile_actual_subgraph_cost_plan(
    document: &Document,
    supergraph_state: &SupergraphState,
    default_costs: &DemandControlDefaultCosts,
    abstract_types: DemandControlAbstractTypes,
) -> CompiledSubgraphActualCostPlan {
    let operation_def = &document.operation;
    let root_type_name =
        supergraph_state.expect_root_type_name(operation_def.operation_kind.as_ref());
    let compiler = ActualCostCompiler {
        fragments: &document.fragments,
        supergraph: supergraph_state,
        default_costs,
        abstract_types,
        nodes: RefCell::new(NodesBuilder::new()),
        grouped: Cell::new(false),
    };

    // Detect if every top-level selection is a `_entities` field (with or without alias).
    // This covers FlattenFetch (single `_entities`) and BatchFetch (multiple `_eN: _entities`).
    let all_entity_fields = !operation_def.selection_set.items.is_empty()
        && operation_def
            .selection_set
            .items
            .iter()
            .all(|item| matches!(item, SelectionItem::Field(f) if f.name == "_entities"));

    let root = if all_entity_fields {
        let mut groups = Vec::with_capacity(operation_def.selection_set.items.len());

        for item in &operation_def.selection_set.items {
            let SelectionItem::Field(field) = item else {
                continue;
            };

            let mut referenced_entity_types = AHashSet::default();
            collect_entity_root_type_conditions(&field.selections, &mut referenced_entity_types);

            let mut entity_plans_by_type = AHashMap::default();
            for type_name in referenced_entity_types {
                entity_plans_by_type.insert(
                    type_name.into(),
                    CompiledEntityTypePlan {
                        type_cost: demand_control_definition_cost(
                            supergraph_state,
                            type_name,
                            default_costs,
                        ),
                        selections: compiler
                            .selection_set(&[Scoped::new(&field.selections)], type_name),
                    },
                );
            }

            groups.push(CompiledEntityGroup {
                response_key: field.selection_identifier().into(),
                entity_plans_by_type,
            });
        }

        CompiledActualCostRootPlan::EntityGroups(groups.into_boxed_slice())
    } else {
        CompiledActualCostRootPlan::SelectionSet(
            compiler.selection_set(&[Scoped::new(&operation_def.selection_set)], root_type_name),
        )
    };

    CompiledSubgraphActualCostPlan {
        root,
        nodes: compiler
            .nodes
            .into_inner()
            .finish(default_costs.input_object),
    }
}

pub fn compile_actual_response_shape_cost_plan(
    operation: &OperationDefinition,
    root_type_name: &str,
    supergraph_state: &SupergraphState,
    default_costs: &DemandControlDefaultCosts,
    abstract_types: DemandControlAbstractTypes,
) -> CompiledResponseShapeActualCostPlan {
    let compiler = ActualCostCompiler {
        // normalized operations have their fragment spreads inlined
        fragments: &[],
        supergraph: supergraph_state,
        default_costs,
        abstract_types,
        nodes: RefCell::new(NodesBuilder::new()),
        grouped: Cell::new(false),
    };
    let root = compiler.selection_set(&[Scoped::new(&operation.selection_set)], root_type_name);
    CompiledResponseShapeActualCostPlan {
        root,
        nodes: compiler
            .nodes
            .into_inner()
            .finish(default_costs.input_object),
    }
}

fn collect_entity_root_type_conditions<'a>(
    selection_set: &'a SelectionSet,
    out: &mut AHashSet<&'a str>,
) {
    for item in &selection_set.items {
        if let SelectionItem::InlineFragment(fragment) = item {
            out.insert(fragment.type_condition.as_str());
        }
    }
}

pub fn estimate_actual_subgraph_response_cost_with_compiled_plan(
    plan: &CompiledSubgraphActualCostPlan,
    response_data: &Value<'_>,
    variable_values: &Option<HashMap<String, sonic_rs::Value>>,
    supergraph: &SupergraphState,
) -> u64 {
    let eval = Eval {
        nodes: &plan.nodes,
        variable_values,
        supergraph,
    };
    match &plan.root {
        CompiledActualCostRootPlan::SelectionSet(set) => eval.set(*set, response_data),
        CompiledActualCostRootPlan::EntityGroups(groups) => {
            let mut total = 0_u64;
            for group in groups {
                let entities = response_data
                    .as_object()
                    .and_then(|obj| response_object_get(obj, &group.response_key))
                    .and_then(|value| match value {
                        Value::Array(items) => Some(items),
                        _ => None,
                    });

                let Some(entities) = entities else {
                    continue;
                };

                for entity in entities.iter() {
                    let entity_type = entity
                        .as_object()
                        .and_then(|obj| response_object_get(obj, "__typename"))
                        .and_then(|value| value.as_str());

                    // If typename is present, look it up in the map. Otherwise, when the map
                    // has exactly one entry (the common federation case where each _entities fetch
                    // targets a single type), use that plan — all representations in this fetch
                    // are of that type.
                    let entity_plan = entity_type
                        .and_then(|t| group.entity_plans_by_type.get(t))
                        .or_else(|| {
                            if group.entity_plans_by_type.len() == 1 {
                                group.entity_plans_by_type.values().next()
                            } else {
                                None
                            }
                        });

                    let Some(entity_plan) = entity_plan else {
                        continue;
                    };

                    // Charge the entity's own type cost once per returned
                    // entity (mirrors the per-item cost of a list field),
                    // then add the cost of walking its selections.
                    total = total.saturating_add(entity_plan.type_cost);
                    total = total.saturating_add(eval.set(entity_plan.selections, entity));
                }
            }

            total
        }
    }
}

pub fn estimate_actual_response_shape_cost_with_compiled_plan(
    plan: &CompiledResponseShapeActualCostPlan,
    response_data: &Value<'_>,
    variable_values: &Option<HashMap<String, sonic_rs::Value>>,
    supergraph: &SupergraphState,
) -> u64 {
    let eval = Eval {
        nodes: &plan.nodes,
        variable_values,
        supergraph,
    };
    eval.set(plan.root, response_data)
}

struct ActualCostCompiler<'a> {
    fragments: &'a [FragmentDefinition],
    supergraph: &'a SupergraphState,
    default_costs: &'a DemandControlDefaultCosts,
    abstract_types: DemandControlAbstractTypes,
    /// Borrowed only to add to it, never across a call that compiles more
    nodes: RefCell<NodesBuilder<'a>>,
    /// Compiling the fields of an abstract type's groups, which can share sub-selections, see
    /// `SetKey`. Nothing else compiles a selection set twice, so only then is it looked up.
    grouped: Cell<bool>,
}

impl<'a> ActualCostCompiler<'a> {
    /// Compiles a selection set into `nodes`, its index there
    fn selection_set(&self, selections: &[Scoped<'a>], parent_type_name: &'a str) -> u32 {
        if self.abstract_types == DemandControlAbstractTypes::Sum {
            // `sum` merges nothing, so nothing is inherited
            let mut fields = Vec::new();
            let mut fragments = Vec::new();
            for selection_set in selections {
                self.sum_items(
                    selection_set.set,
                    parent_type_name,
                    &mut fields,
                    &mut fragments,
                );
            }
            let by_type = (!fragments.is_empty()).then(|| ByType::Fragments(fragments.into()));
            return self.nodes.borrow_mut().set(fields, by_type);
        }
        if !self.grouped.get() {
            return self.merged_selection_set(selections, parent_type_name);
        }
        let key: SetKey<'a> = (
            parent_type_name,
            selections
                .iter()
                .map(|selection| {
                    (
                        selection.set as *const SelectionSet,
                        selection.conditions.clone(),
                    )
                })
                .collect(),
        );
        if let Some(set) = self.nodes.borrow().compiled.get(&key) {
            return *set;
        }
        let set = self.merged_selection_set(selections, parent_type_name);
        self.nodes.borrow_mut().compiled.insert(key, set);
        set
    }

    /// `selection_set` under `max`
    fn merged_selection_set(&self, selections: &[Scoped<'a>], parent_type_name: &'a str) -> u32 {
        match fast_shape(
            selections,
            parent_type_name,
            self.fragments,
            self.supergraph,
        ) {
            Some(FastShape::Plain(plain)) => {
                let fields = self.plain_fields(plain);
                return self.nodes.borrow_mut().set(fields, None);
            }
            Some(FastShape::PerType { shared, fragments }) => {
                let mut group_by_type = Vec::with_capacity(fragments.len());
                let mut groups = Vec::with_capacity(fragments.len());
                for (type_name, fragment) in fragments {
                    group_by_type.push((type_name.into(), groups.len() as u32));
                    let fields = self.plain_fields(fragment);
                    groups.push(self.nodes.borrow_mut().fields(fields));
                }
                let fields = self.plain_fields(shared);
                let by_type = ByType::Groups {
                    group_by_type: sorted(group_by_type),
                    groups: groups.into(),
                    fallback: NONE,
                };
                return self.nodes.borrow_mut().set(fields, Some(by_type));
            }
            None => {}
        }
        let SelectionGroups {
            shared,
            groups,
            fallback,
        } = group_selections(
            selections,
            parent_type_name,
            self.fragments,
            self.supergraph,
        );
        let compile_fields = |fields: Vec<MergedField<'a>>| {
            let grouped = self.grouped.replace(true);
            let compiled = fields
                .iter()
                .map(|field| self.field(field.as_ref()))
                .collect::<Vec<_>>();
            self.grouped.set(grouped);
            compiled
        };

        let Some(fallback) = fallback else {
            let fields = groups
                .into_iter()
                .next()
                .map(|group| compile_fields(group.fields))
                .unwrap_or_default();
            return self.nodes.borrow_mut().set(fields, None);
        };

        let mut group_by_type =
            Vec::with_capacity(groups.iter().map(|group| group.types.len()).sum());
        let mut compiled_groups = Vec::with_capacity(groups.len());
        for group in groups {
            for type_name in group.types {
                group_by_type.push((type_name.into(), compiled_groups.len() as u32));
            }
            let fields = compile_fields(group.fields);
            compiled_groups.push(self.nodes.borrow_mut().fields(fields));
        }
        let fields = compile_fields(fallback);
        let fallback = compiled_groups.len() as u32;
        compiled_groups.push(self.nodes.borrow_mut().fields(fields));
        let by_type = ByType::Groups {
            group_by_type: sorted(group_by_type),
            groups: compiled_groups.into(),
            fallback,
        };
        let fields = compile_fields(shared);
        self.nodes.borrow_mut().set(fields, Some(by_type))
    }

    /// Every field and every fragment that applies adds up, a field selected twice counts twice
    fn sum_items(
        &self,
        selection_set: &'a SelectionSet,
        parent_type_name: &'a str,
        fields: &mut Vec<FieldNode>,
        fragments: &mut Vec<FragmentNode>,
    ) {
        for item in &selection_set.items {
            let mut conditions = NONE;
            let (type_condition, selections) = match item {
                SelectionItem::Field(field) => {
                    fields.push(with_plain_field(parent_type_name, field, |field_ref| {
                        self.field(field_ref)
                    }));
                    continue;
                }
                SelectionItem::InlineFragment(fragment) => {
                    if fragment.include_if.is_some() || fragment.skip_if.is_some() {
                        let condition = (fragment.include_if.clone(), fragment.skip_if.clone());
                        let mut nodes = self.nodes.borrow_mut();
                        nodes.conditions.push(Box::new([Box::new([condition])]));
                        conditions = nodes.conditions.len() as u32 - 1;
                    }
                    (fragment.type_condition.as_str(), &fragment.selections)
                }
                SelectionItem::FragmentSpread(name) => {
                    let Some(fragment) = self.fragments.iter().find(|f| f.name == *name) else {
                        continue;
                    };
                    (fragment.type_condition.as_str(), &fragment.selection_set)
                }
            };
            let child = self.selection_set(&[Scoped::new(selections)], type_condition);
            fragments.push(FragmentNode {
                type_condition: (type_condition != parent_type_name).then(|| type_condition.into()),
                is_abstract: !matches!(
                    self.supergraph.definitions.get(type_condition),
                    Some(SupergraphDefinition::Object(_))
                ),
                child,
                conditions,
            });
        }
    }

    fn plain_fields(&self, plain: PlainSelection<'a>) -> Vec<FieldNode> {
        let mut fields = Vec::new();
        plain.for_each(|field| {
            fields.push(with_plain_field(plain.parent_type, field, |field_ref| {
                self.field(field_ref)
            }));
        });
        fields
    }

    fn field(&self, merged: FieldRef<'_, 'a>) -> FieldNode {
        let field = merged.field;
        let conditions = if merged.alternatives.is_empty() {
            NONE
        } else {
            let conditions = merged
                .alternatives
                .iter()
                .map(|conditions| {
                    conditions
                        .iter()
                        .map(|(include_if, skip_if)| {
                            (include_if.map(str::to_string), skip_if.map(str::to_string))
                        })
                        .collect()
                })
                .collect();
            let mut nodes = self.nodes.borrow_mut();
            nodes.conditions.push(conditions);
            nodes.conditions.len() as u32 - 1
        };
        let key = field.selection_identifier();
        let key_start = self.nodes.borrow_mut().key(key);

        // `__typename` is a built-in introspection field returning String. It
        // never appears in the parent type's `fields()` map, so the generic
        // fallback below would compute `return_type_cost = dc_type_cost(parent)`
        // (e.g. 1 for an interface/union/object), which would wrongly inflate
        // the actual cost. Treat it as a free scalar.
        if field.name.as_str() == "__typename" {
            return FieldNode {
                field_base_cost: 0,
                return_type_cost: 0,
                key_start,
                key_len: key.len() as u32,
                child: EMPTY_SET,
                conditions,
                input_object_arguments: NONE,
                list_depth: 0,
            };
        }

        let supergraph_state = self.supergraph;
        let parent_type_name = merged.parent_type;
        let field_def = supergraph_state
            .definitions
            .get(parent_type_name)
            .and_then(|definition| definition.fields().get(field.name.as_str()));

        let mut input_object_arguments = Vec::new();
        let (return_type_name, list_depth, field_base_cost) = if let Some(definition) = field_def {
            let mut base = definition
                .cost
                .as_ref()
                .map(|cost| cost.weight)
                .unwrap_or(0);

            if let Some(arguments) = &field.arguments {
                for (key, value) in arguments {
                    if let Some(cost) = definition.cost_by_arguments.get(key) {
                        base = base.saturating_add(cost.weight);
                    }
                    // `@cost` on input object fields counts too, like in the estimated cost.
                    // It depends on the value, so it's worked out per request.
                    if let Some(arg_type) = definition.argument_types.get(key) {
                        if is_input_object_typed(arg_type, supergraph_state) {
                            input_object_arguments.push((value.clone(), arg_type.clone()));
                        }
                    }
                }
            }

            (
                definition.field_type.inner_type(),
                definition.field_type.list_depth(),
                base,
            )
        } else {
            (parent_type_name, 0, 0)
        };

        let input_object_arguments = if input_object_arguments.is_empty() {
            NONE
        } else {
            let mut nodes = self.nodes.borrow_mut();
            nodes
                .input_object_arguments
                .push(input_object_arguments.into_boxed_slice());
            nodes.input_object_arguments.len() as u32 - 1
        };
        let child = self.selection_set(merged.selections, return_type_name);

        FieldNode {
            field_base_cost,
            return_type_cost: demand_control_definition_cost(
                supergraph_state,
                return_type_name,
                self.default_costs,
            ),
            key_start,
            key_len: key.len() as u32,
            child,
            conditions,
            input_object_arguments,
            list_depth: list_depth.min(u8::MAX as usize) as u8,
        }
    }
}

/// `group_by_type`, sorted to be searched
fn sorted(mut group_by_type: Vec<(Box<str>, u32)>) -> Box<[(Box<str>, u32)]> {
    group_by_type.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    group_by_type.into_boxed_slice()
}

/// Evaluates a compiled plan against a response
struct Eval<'p> {
    nodes: &'p PlanNodes,
    variable_values: &'p Option<HashMap<String, sonic_rs::Value>>,
    supergraph: &'p SupergraphState,
}

impl Eval<'_> {
    fn set(&self, set: u32, parent_value: &Value<'_>) -> u64 {
        let set = self.nodes.sets[set as usize];
        let sum = |range: FieldRange| {
            let fields = &self.nodes.fields[range.start as usize..][..range.len as usize];
            fields.iter().fold(0_u64, |total, field| {
                total.saturating_add(self.field(field, parent_value))
            })
        };
        if set.by_type == NONE {
            return sum(set.fields);
        }
        match &self.nodes.by_type[set.by_type as usize] {
            ByType::Groups {
                group_by_type,
                groups,
                fallback,
            } => {
                let group = typename(parent_value)
                    .and_then(|typename| {
                        let found =
                            group_by_type.binary_search_by(|(name, _)| name.as_ref().cmp(typename));
                        found.ok().map(|at| group_by_type[at].1)
                    })
                    .unwrap_or(*fallback);
                let fields = sum(set.fields);
                match group {
                    NONE => fields,
                    group => fields.saturating_add(sum(groups[group as usize])),
                }
            }
            ByType::Fragments(fragments) => fragments
                .iter()
                .filter(|fragment| self.fragment_applies(parent_value, fragment))
                .fold(sum(set.fields), |total, fragment| {
                    total.saturating_add(self.set(fragment.child, parent_value))
                }),
        }
    }

    fn fragment_applies(&self, parent_value: &Value<'_>, fragment: &FragmentNode) -> bool {
        if fragment.conditions != NONE && !self.included(fragment.conditions) {
            return false;
        }
        let Some(type_condition) = fragment.type_condition.as_deref() else {
            return true;
        };
        let Some(typename) = typename(parent_value) else {
            return false;
        };
        // `... on Product` applies to a `Book`, and to a `Product` too, which is what a subgraph
        // with `Product` as an `@interfaceObject` returns
        typename == type_condition
            || fragment.is_abstract
                && self
                    .supergraph
                    .all_possible_types(type_condition)
                    .is_some_and(|types| types.contains(typename))
    }

    /// Whether one of the alternatives at `conditions` in `PlanNodes::conditions` holds
    fn included(&self, conditions: u32) -> bool {
        let alternatives = &self.nodes.conditions[conditions as usize];
        alternatives.iter().any(|conditions| {
            conditions.iter().all(|(include_if, skip_if)| {
                is_conditionally_included_for_actual_from_flags(
                    include_if.as_deref(),
                    skip_if.as_deref(),
                    self.variable_values,
                )
            })
        })
    }

    fn field(&self, field: &FieldNode, parent_value: &Value<'_>) -> u64 {
        if field.conditions != NONE && !self.included(field.conditions) {
            return 0;
        }

        let mut field_base_cost = field.field_base_cost;
        if field.input_object_arguments != NONE {
            let arguments =
                &self.nodes.input_object_arguments[field.input_object_arguments as usize];
            for (value, value_type) in arguments.iter() {
                field_base_cost = field_base_cost.saturating_add(estimate_input_value_cost(
                    value,
                    value_type,
                    self.supergraph,
                    self.variable_values,
                    self.nodes.input_object_cost,
                ));
            }
        }

        // bytes, a `str` slice checks char boundaries on every field
        let start = field.key_start as usize;
        let key = &self.nodes.keys.as_bytes()[start..start + field.key_len as usize];
        let value = parent_value.as_object().and_then(|obj| {
            obj.iter()
                .find(|(name, _)| name.as_bytes() == key)
                .map(|(_, value)| value)
        });

        if field.list_depth > 0 {
            let Some(Value::Array(items)) = value else {
                return field_base_cost;
            };
            return field_base_cost.saturating_add(self.list_items(field, items, field.list_depth));
        }

        let Some(value) = value else {
            return field_base_cost;
        };

        if value.is_null() {
            return field_base_cost;
        }

        field_base_cost
            .saturating_add(field.return_type_cost)
            .saturating_add(self.set(field.child, value))
    }

    /// The items of a list `depth` lists deep, like 2 for `[[Product]]`. Only the innermost items
    /// cost, the lists around them are free, and so is a `null`, in place of an inner list or of
    /// an item, like a `null` field outside a list.
    fn list_items(&self, field: &FieldNode, items: &[Value<'_>], depth: u8) -> u64 {
        items.iter().fold(0_u64, |total, item| {
            let cost = match item {
                Value::Array(inner) if depth > 1 => self.list_items(field, inner, depth - 1),
                _ if depth > 1 => 0,
                Value::Null => 0,
                item => field
                    .return_type_cost
                    .saturating_add(self.set(field.child, item)),
            };
            total.saturating_add(cost)
        })
    }
}

fn typename<'v>(value: &'v Value<'_>) -> Option<&'v str> {
    value
        .as_object()
        .and_then(|obj| response_object_get(obj, "__typename"))
        .and_then(|typename| typename.as_str())
}

#[inline]
fn response_object_get<'a>(obj: &'a [(&'a str, Value<'a>)], key: &str) -> Option<&'a Value<'a>> {
    obj.iter().find(|(k, _)| *k == key).map(|(_, v)| v)
}

pub fn demand_control_definition_cost(
    supergraph_state: &SupergraphState,
    type_name: &str,
    default_costs: &DemandControlDefaultCosts,
) -> u64 {
    let Some(definition) = supergraph_state.definitions.get(type_name) else {
        // built-in scalars aren't in the supergraph
        return match type_name {
            "String" | "Int" | "Float" | "Boolean" | "ID" => default_costs.scalar,
            _ => 0,
        };
    };

    let weight = |cost: &Option<CostDirective>, default: u64| {
        cost.as_ref().map(|cost| cost.weight).unwrap_or(default)
    };
    match definition {
        SupergraphDefinition::Object(def) => weight(&def.cost, 1),
        // as costly as the costliest of its types that has a `@cost`, a type without one doesn't
        // count, 1 when none has one
        SupergraphDefinition::Interface(_) | SupergraphDefinition::Union(_) => supergraph_state
            .all_possible_types(type_name)
            .into_iter()
            .flatten()
            .filter_map(
                |type_name| match supergraph_state.definitions.get(type_name) {
                    Some(SupergraphDefinition::Object(def)) => {
                        def.cost.as_ref().map(|cost| cost.weight)
                    }
                    _ => None,
                },
            )
            .max()
            .unwrap_or(1),
        SupergraphDefinition::Enum(def) => weight(&def.cost, default_costs.enum_value),
        SupergraphDefinition::Scalar(def) => weight(&def.cost, default_costs.scalar),
        SupergraphDefinition::InputObject(_) => 0,
    }
}

fn is_conditionally_included_for_actual_from_flags(
    include_if: Option<&str>,
    skip_if: Option<&str>,
    variable_values: &Option<HashMap<String, sonic_rs::Value>>,
) -> bool {
    if let Some(skip_if) = skip_if {
        if variable_equals_true(variable_values, skip_if) {
            return false;
        }
    }

    if let Some(include_if) = include_if {
        return variable_equals_true(variable_values, include_if);
    }

    true
}

fn variable_equals_true(
    variable_values: &Option<HashMap<String, sonic_rs::Value>>,
    variable_name: &str,
) -> bool {
    variable_values
        .as_ref()
        .and_then(|vars| vars.get(variable_name))
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{
        compile_actual_response_shape_cost_plan, compile_actual_subgraph_cost_plan,
        estimate_actual_response_shape_cost_with_compiled_plan,
        estimate_actual_subgraph_response_cost_with_compiled_plan, DemandControlAbstractTypes,
    };
    use crate::executor::response::value::Value;
    use crate::query_planner::{
        ast::normalization::normalize_operation,
        planner::plan_nodes::planning::PlanNode,
        state::supergraph_state::SupergraphState,
        tests::testkit::{build_query_plan_with_defaults, read_supergraph},
        utils::parsing::{parse_operation, parse_schema},
    };

    const FIXTURE: &str = "fixture/tests/abstract-types.supergraph.graphql";

    /// The actual cost of `query` for one `Book` and one `Magazine`, with the client's
    /// operation and with the subgraph's
    fn actual_costs(query: &str, abstract_types: DemandControlAbstractTypes) -> (u64, u64) {
        let schema = parse_schema(&read_supergraph(FIXTURE));
        let supergraph = SupergraphState::new(&schema);
        let variables = Some(HashMap::from([("v".to_string(), sonic_rs::json!(true))]));
        let json: sonic_rs::Value = sonic_rs::from_str(
            r#"{"products":[
              {"__typename":"Book","dimensions":{"size":"1"}},
              {"__typename":"Magazine","dimensions":{"size":"2"}}
            ]}"#,
        )
        .unwrap();
        let data = Value::from(json.as_ref());

        let normalized = normalize_operation(&supergraph, &parse_operation(query), None).unwrap();
        let plan = compile_actual_response_shape_cost_plan(
            normalized.executable_operation(),
            "Query",
            &supergraph,
            &Default::default(),
            abstract_types,
        );
        let by_response_shape = estimate_actual_response_shape_cost_with_compiled_plan(
            &plan,
            &data,
            &variables,
            &supergraph,
        );

        let query_plan = build_query_plan_with_defaults(FIXTURE, parse_operation(query)).unwrap();
        let Some(PlanNode::Fetch(fetch)) = query_plan.node() else {
            panic!("expected a single fetch, got {query_plan}");
        };
        let plan = compile_actual_subgraph_cost_plan(
            &fetch.operation.document,
            &supergraph,
            &Default::default(),
            abstract_types,
        );
        let by_subgraph = estimate_actual_subgraph_response_cost_with_compiled_plan(
            &plan,
            &data,
            &variables,
            &supergraph,
        );

        (by_response_shape, by_subgraph)
    }

    /// `... on Product @include(if: $v)` stays on `Product`, the interface, and a `Book` is still
    /// a `Product`, so its fields count
    #[test]
    fn conditional_fragment_on_an_interface_counts_its_fields() {
        for abstract_types in [
            DemandControlAbstractTypes::Sum,
            DemandControlAbstractTypes::Max,
        ] {
            let plain = actual_costs("{ products { dimensions { size } } }", abstract_types);
            assert_eq!(plain, (4, 4));
            assert_eq!(
                actual_costs(
                    "query($v: Boolean!) { products { ... on Product @include(if: $v) { dimensions { size } } } }",
                    abstract_types
                ),
                plain
            );
        }
    }

    /// `type` on the interface and in `... on Point` is one field of the response, `max` counts
    /// it once and `sum` twice. A `Polygon` doesn't get `coordinates`.
    #[test]
    fn a_field_selected_twice() {
        use DemandControlAbstractTypes::{Max, Sum};
        let query =
            "{ channels { geoLocation { type ... on Point { __typename type coordinates } } } }";
        // 2 channels + 2 geoLocations + the Point's type and coordinates + the Polygon's type
        field_selected_twice(Max, query, None, 2 + 2 + 2 + 1);
        // and the Point's type again
        field_selected_twice(Sum, query, None, 2 + 2 + 3 + 1);

        // the Point's `type` counts once either way, the Polygon's only when `$t` is true
        let query = "query($t: Boolean!) {
          channels { geoLocation { type @include(if: $t) ... on Point { __typename type coordinates } } }
        }";
        field_selected_twice(Max, query, Some(true), 2 + 2 + 2 + 1);
        field_selected_twice(Max, query, Some(false), 2 + 2 + 2);
    }

    /// Under `max`, fragments that repeat fields at every level compile to a plan that grows
    /// with the depth, each level adding as much, not to one that grows exponentially
    #[test]
    fn nested_overlapping_fragments_compile_linearly() {
        let level = "id ... on NodeA { id @include(if: $v) next { id } } ... on NodeB { id @include(if: $v) next { id } }";
        let supergraph = SupergraphState::new(&parse_schema(&read_supergraph(
            "fixture/tests/demand-control-abstract.supergraph.graphql",
        )));
        let sets = |depth: usize| {
            let mut query = format!("query($v: Boolean!) {{ node {{ {level} NEXT }} }}");
            for _ in 0..depth {
                query = query.replace("NEXT", &format!("next {{ {level} NEXT }}"));
            }
            let query = query.replace("NEXT", "");
            let normalized =
                normalize_operation(&supergraph, &parse_operation(&query), None).unwrap();
            compile_actual_response_shape_cost_plan(
                normalized.executable_operation(),
                "Query",
                &supergraph,
                &Default::default(),
                DemandControlAbstractTypes::Max,
            )
            .nodes
            .sets
            .len()
        };
        assert_eq!(sets(12) - sets(11), sets(11) - sets(10));
    }

    /// A fragment that's skipped costs nothing, `bbox` costs 5 on a `Point`
    #[test]
    fn a_skipped_fragment_costs_nothing() {
        use DemandControlAbstractTypes::{Max, Sum};
        let query = "query($t: Boolean!) {
          channels { geoLocation { __typename ... on Point @include(if: $t) { bbox } } }
        }";
        for abstract_types in [Sum, Max] {
            // 2 channels + 2 geoLocations
            field_selected_twice(abstract_types, query, Some(false), 2 + 2);
            // and the Point's `bbox`, missing from the response, so only its own cost
            field_selected_twice(abstract_types, query, Some(true), 2 + 2 + 5);
        }
    }

    fn field_selected_twice(
        abstract_types: DemandControlAbstractTypes,
        query: &str,
        t: Option<bool>,
        expected: u64,
    ) {
        let fixture = "fixture/tests/demand-control-abstract.supergraph.graphql";
        let supergraph = SupergraphState::new(&parse_schema(&read_supergraph(fixture)));
        let default_costs: crate::config::demand_control::DemandControlDefaultCosts =
            sonic_rs::from_str(r#"{ "scalar": 1 }"#).unwrap();
        let variables = t.map(|t| HashMap::from([("t".to_string(), sonic_rs::json!(t))]));
        let json: sonic_rs::Value = sonic_rs::from_str(
            r#"{"channels":[
              {"geoLocation":{"__typename":"Point","type":"Point","coordinates":"1,2"}},
              {"geoLocation":{"__typename":"Polygon","type":"Polygon"}}
            ]}"#,
        )
        .unwrap();
        let data = Value::from(json.as_ref());

        let normalized = normalize_operation(&supergraph, &parse_operation(query), None).unwrap();
        let plan = compile_actual_response_shape_cost_plan(
            normalized.executable_operation(),
            "Query",
            &supergraph,
            &default_costs,
            abstract_types,
        );
        assert_eq!(
            estimate_actual_response_shape_cost_with_compiled_plan(
                &plan,
                &data,
                &variables,
                &supergraph
            ),
            expected
        );

        let query_plan = build_query_plan_with_defaults(fixture, parse_operation(query)).unwrap();
        let Some(PlanNode::Fetch(fetch)) = query_plan.node() else {
            panic!("expected a single fetch, got {query_plan}");
        };
        let plan = compile_actual_subgraph_cost_plan(
            &fetch.operation.document,
            &supergraph,
            &default_costs,
            abstract_types,
        );
        assert_eq!(
            estimate_actual_subgraph_response_cost_with_compiled_plan(
                &plan,
                &data,
                &variables,
                &supergraph
            ),
            expected
        );
    }

    /// Every `Product` in `[[Product]]` costs, and so do its own `reviews`, not every inner list
    #[test]
    fn list_of_lists_costs_every_object() {
        let schema = parse_schema(&read_supergraph(
            "fixture/tests/nested-entity-lists.supergraph.graphql",
        ));
        let supergraph = SupergraphState::new(&schema);
        let cost = |query: &str, data: &str| {
            let normalized =
                normalize_operation(&supergraph, &parse_operation(query), None).unwrap();
            let plan = compile_actual_response_shape_cost_plan(
                normalized.executable_operation(),
                "Query",
                &supergraph,
                &Default::default(),
                Default::default(),
            );
            let json: sonic_rs::Value = sonic_rs::from_str(data).unwrap();
            estimate_actual_response_shape_cost_with_compiled_plan(
                &plan,
                &Value::from(json.as_ref()),
                &None,
                &supergraph,
            )
        };

        let grid = r#"{"grid":[[{"id":"1"},{"id":"2"}],[{"id":"3"}]]}"#;
        assert_eq!(cost("{ grid { id } }", grid), 3);
        // a `null` row is no product, and neither is a `null` in a row
        let grid = r#"{"grid":[[{"id":"1"},{"id":"2"}],null]}"#;
        assert_eq!(cost("{ grid { id } }", grid), 2);
        let grid = r#"{"grid":[[{"id":"1"},null]]}"#;
        assert_eq!(cost("{ grid { id } }", grid), 1);
        let cube = r#"{"cube":[[[{"id":"1"}],[{"id":"2"}]],[[{"id":"3"}]]]}"#;
        assert_eq!(cost("{ cube { id } }", cube), 3);
        // 2 products and 3 reviews
        let grid = r#"{"grid":[[
          {"reviews":[[{"id":"r1"},{"id":"r2"}]]},
          {"reviews":[[{"id":"r3"}]]}
        ]]}"#;
        assert_eq!(cost("{ grid { reviews { id } } }", grid), 5);
    }
}
