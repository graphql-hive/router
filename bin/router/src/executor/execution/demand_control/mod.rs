use std::{collections::BTreeMap, sync::Arc};

use crate::config::demand_control::{
    DemandControlAbstractTypes, DemandControlActualCostMode, DemandControlConfig,
    DemandControlDefaultCosts, DemandControlExposeHeadersConfig, DemandControlMode,
};
use crate::executor::plugins::hooks::on_supergraph_load::SupergraphSnapshot;
use crate::executor::variables::CoercedVariables;
use crate::pipeline::demand_control::formula::{
    is_input_object_typed, CostGroup, CostVariable, InputCost, ProgramVariables,
};
use crate::query_planner::planner::doc::{
    Dir as DocDir, Doc, Field as DocField, Sel as DocSel, Value as DocValue,
};
use crate::query_planner::planner::plan_nodes::ConditionGroup;
use crate::query_planner::state::supergraph_state::SupergraphState;
use crate::sdl::Kind;
use crate::telemetry::{
    metrics::demand_control_metrics::{DemandControlMetricsRecorder, DemandControlResultCode},
    traces::spans::graphql::GraphQLOperationSpan,
};
use ahash::{HashMap as AHashMap, HashSet as AHashSet};
use http::HeaderValue;
use merged_selection::{set_key, MergedField, Scoped, SelectionGroups, Selections, SetKey};

use crate::executor::{
    headers::{plan::HeaderAggregationStrategy, response::ResponseHeaderAggregator},
    response::value::Value,
};

pub(crate) mod merged_selection;

/// How the config says to cost what the schema leaves open
#[derive(Clone, Copy, Debug, Default)]
pub struct CostOptions {
    pub default_costs: DemandControlDefaultCosts,
    pub abstract_types: DemandControlAbstractTypes,
}

impl From<&DemandControlConfig> for CostOptions {
    fn from(config: &DemandControlConfig) -> Self {
        Self {
            default_costs: config.default_costs,
            abstract_types: config.abstract_types,
        }
    }
}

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
}

impl DemandControlExecutionSubgraphsContext {
    pub fn is_subgraph_blocked(&self, subgraph_name: &str) -> bool {
        self.blocked_subgraphs.contains_key(subgraph_name)
    }
}

pub struct DemandControlExecutionActualCostContext {
    pub cost_mode: DemandControlActualCostMode,
    pub cost_plan: Arc<CompiledActualCostPlan>,
    /// To price input object arguments, whose values may come from variables.
    pub supergraph: SupergraphSnapshot,
}

impl std::fmt::Debug for DemandControlExecutionActualCostContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DemandControlExecutionActualCostContext")
            .field("cost_mode", &self.cost_mode)
            .field("cost_plan", &self.cost_plan)
            .finish_non_exhaustive()
    }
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
        let max = self.operation.operation_max_cost;
        if actual > max {
            tracing::warn!(
                target: crate::telemetry::logging::targets::DEMAND_CONTROL,
                operation_name = ?operation_name,
                actual_cost = actual,
                estimated_cost = self.evaluation.estimated_cost,
                max_cost = max,
                "actual cost exceeds max cost (not enforced)"
            );
        }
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

#[derive(Debug)]
pub struct CompiledSubgraphActualCostPlan {
    root: CompiledActualCostRootPlan,
    /// `default_costs.input_object`, for the input objects in variables
    input_object_cost: u64,
}

#[derive(Debug)]
pub struct CompiledResponseShapeActualCostPlan {
    root: CompiledSelectionSetActualCostPlan,
    /// `default_costs.input_object`, for the input objects in variables
    input_object_cost: u64,
}

#[derive(Debug)]
enum CompiledActualCostRootPlan {
    SelectionSet(CompiledSelectionSetActualCostPlan),
    /// One or more `_entities` groups, keyed by response key (field name or alias).
    /// Handles both FlattenFetch (`_entities`) and BatchFetch (`_e0: _entities`, `_e1: _entities`).
    EntityGroups(Vec<CompiledEntityGroup>),
}

#[derive(Debug)]
struct CompiledEntityGroup {
    response_key: String,
    entity_plans_by_type: AHashMap<String, CompiledEntityTypePlan>,
}

#[derive(Debug)]
struct CompiledEntityTypePlan {
    /// Cost of the entity's own type (e.g. 1 for an Object, or whatever
    /// the type's `@cost` weight is). Charged once per entity returned by
    /// `_entities`, on top of the child selection cost.
    type_cost: u64,
    selections: CompiledSelectionSetActualCostPlan,
}

#[derive(Debug, Default)]
struct CompiledSelectionSetActualCostPlan {
    items: Vec<CompiledSelectionItemActualCostPlan>,
}

#[derive(Debug)]
enum CompiledSelectionItemActualCostPlan {
    Field(CompiledFieldActualCostPlan),
    InlineFragment(CompiledInlineFragmentActualCostPlan),
    /// `abstract_types: max`, what an object gets on top for its type
    PerType(Box<CompiledTypeGroups>),
    /// `abstract_types: max`, a selection set compiled once and used in several places
    Shared(Arc<CompiledSelectionSetActualCostPlan>),
}

/// The fields of an abstract selection by the type of the object
#[derive(Debug)]
struct CompiledTypeGroups {
    /// `(type name, index in groups)`, sorted by name
    group_by_type: Box<[(Box<str>, usize)]>,
    groups: Box<[CompiledSelectionSetActualCostPlan]>,
    /// For a type none of them lists
    fallback: CompiledSelectionSetActualCostPlan,
}

#[derive(Debug)]
struct CompiledFieldActualCostPlan {
    response_key: String,
    field_base_cost: u64,
    /// Input object arguments, priced per request as their values can be variables.
    input_object_arguments: Vec<InputCost>,
    return_type_cost: u64,
    /// How many lists wrap the type, 2 for `[[Product]]`
    list_depth: usize,
    /// When it's in the response: its `@include`/`@skip` and those of the fragments around it.
    /// An empty group always holds.
    when: CostGroup,
    child: CompiledSelectionSetActualCostPlan,
}

#[derive(Debug)]
struct CompiledInlineFragmentActualCostPlan {
    /// The object types the fragment applies to. `None` when it's on its parent's own type, like
    /// `products { ... on Product @include(if: $v) { ... } }`, so it applies to every object,
    /// with or without `__typename`.
    applies_to: Option<AHashSet<String>>,
    child: CompiledSelectionSetActualCostPlan,
}

/// How the actual cost of one subgraph request's response is counted, from its text as the
/// router parses it
pub fn compile_actual_subgraph_cost_plan(
    doc: &Doc,
    root_type_name: &str,
    supergraph_state: &SupergraphState,
    variables: ProgramVariables<'_>,
    options: CostOptions,
) -> CompiledSubgraphActualCostPlan {
    CompiledSubgraphActualCostPlan {
        root: compile_actual_subgraph_cost_root(
            doc,
            root_type_name,
            supergraph_state,
            variables,
            options,
        ),
        input_object_cost: options.default_costs.input_object,
    }
}

fn compile_actual_subgraph_cost_root(
    doc: &Doc,
    root_type_name: &str,
    supergraph_state: &SupergraphState,
    variables: ProgramVariables<'_>,
    options: CostOptions,
) -> CompiledActualCostRootPlan {
    let mut walk = ActualCostWalk::new(doc, supergraph_state, variables, &[], options);
    let Some(op) = doc.ops.first() else {
        return CompiledActualCostRootPlan::SelectionSet(Default::default());
    };
    let entity_fields: Option<Vec<&DocField>> = doc
        .set(op.set)
        .iter()
        .map(|sel| match sel {
            DocSel::Field(i) => Some(&doc.fields[*i as usize]).filter(|f| f.name == "_entities"),
            _ => None,
        })
        .collect();
    // only `_entities` at the root, one or one per alias (`_e0: _entities`, ...)
    let Some(entity_fields) = entity_fields.filter(|fields| !fields.is_empty()) else {
        return CompiledActualCostRootPlan::SelectionSet(walk.set(
            &[(ConditionGroup::default(), doc.set(op.set))],
            root_type_name,
            SetLevel::Nested,
        ));
    };
    let groups = entity_fields
        .into_iter()
        .map(|field| {
            let entity_plans_by_type = doc
                .set(field.set)
                .iter()
                .filter_map(|sel| match sel {
                    DocSel::Inline(i) => doc.inlines[*i as usize].cond,
                    _ => None,
                })
                .map(|ty| {
                    let plan = CompiledEntityTypePlan {
                        type_cost: demand_control_definition_cost(
                            supergraph_state,
                            ty,
                            &options.default_costs,
                        ),
                        selections: walk.set(
                            &[(ConditionGroup::default(), doc.set(field.set))],
                            ty,
                            SetLevel::Nested,
                        ),
                    };
                    (ty.to_string(), plan)
                })
                .collect();
            CompiledEntityGroup {
                response_key: field.alias.unwrap_or(field.name).to_string(),
                entity_plans_by_type,
            }
        })
        .collect();
    CompiledActualCostRootPlan::EntityGroups(groups)
}

pub fn estimate_actual_subgraph_response_cost_with_compiled_plan(
    plan: &CompiledSubgraphActualCostPlan,
    response_data: &Value<'_>,
    variable_values: &CoercedVariables,
    supergraph: &SupergraphState,
) -> u64 {
    let counter = ActualCostCounter {
        variables: variable_values,
        schema: supergraph,
        input_object_cost: plan.input_object_cost,
    };
    match &plan.root {
        CompiledActualCostRootPlan::SelectionSet(selection_set) => {
            counter.set(selection_set, response_data)
        }
        CompiledActualCostRootPlan::EntityGroups(groups) => {
            let mut total = 0_u64;
            let entries = response_data.as_object().map_or(&[][..], |o| o.as_slice());
            for group in groups {
                // a `@fromContext` request sent in waves answers each under `<key>_<wave>`
                let key = group.response_key.as_str();
                let ours = |k: &str| {
                    k.strip_prefix(key).is_some_and(|rest| {
                        rest.is_empty()
                            || rest.strip_prefix('_').is_some_and(|wave| {
                                !wave.is_empty() && wave.bytes().all(|b| b.is_ascii_digit())
                            })
                    })
                };
                let entities = entries
                    .iter()
                    .filter(|(k, _)| ours(k))
                    .filter_map(|(_, value)| match value {
                        Value::Array(items) => Some(items.iter()),
                        _ => None,
                    })
                    .flatten();

                for entity in entities {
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
                    total = total.saturating_add(counter.set(&entity_plan.selections, entity));
                }
            }

            total
        }
    }
}

pub fn estimate_actual_response_shape_cost_with_compiled_plan(
    plan: &CompiledResponseShapeActualCostPlan,
    response_data: &Value<'_>,
    variable_values: &CoercedVariables,
    supergraph: &SupergraphState,
) -> u64 {
    let counter = ActualCostCounter {
        variables: variable_values,
        schema: supergraph,
        input_object_cost: plan.input_object_cost,
    };
    counter.set(&plan.root, response_data)
}

/// `compile_actual_response_shape_cost_plan` from the client's text as parsed. Like
/// normalization does: spreads become their fragments, a fragment on the type it's in (or on no
/// type) merges into its parent, fields with one response key and the same conditions merge,
/// fragments on one type merge, `@skip`/`@include` with a literal `if:` are applied, and the
/// router's own introspection fields are left out.
pub fn compile_actual_response_shape_cost_plan_from_doc(
    doc: &Doc,
    operation_name: Option<&str>,
    root_type_name: &str,
    supergraph_state: &SupergraphState,
    variables: ProgramVariables<'_>,
    // name positions of the fields authorization or a plugin's filter took out, sorted
    masked: &[u32],
    options: CostOptions,
) -> CompiledResponseShapeActualCostPlan {
    let mut walk = ActualCostWalk::new(doc, supergraph_state, variables, masked, options);
    let root = doc
        .ops
        .iter()
        .find(|op| operation_name.is_none() || op.name == operation_name)
        .map(|op| {
            walk.set(
                &[(ConditionGroup::default(), doc.set(op.set))],
                root_type_name,
                SetLevel::Root,
            )
        })
        .unwrap_or_default();
    CompiledResponseShapeActualCostPlan {
        root,
        input_object_cost: options.default_costs.input_object,
    }
}

/// The fields of one selection set by response key and conditions, each copy with them
pub(crate) type DocFields<'d> = Vec<(&'d str, Vec<(ConditionGroup, &'d DocField<'d>)>)>;
/// Fragments by type, each set with its conditions
pub(crate) type DocFragments<'d> = Vec<(&'d str, Vec<Scoped<'d>>)>;

/// Works out how the actual cost of a document's selections is counted
struct ActualCostWalk<'d> {
    doc: &'d Doc<'d>,
    schema: &'d SupergraphState<'d>,
    variables: ProgramVariables<'d>,
    /// Name positions of fields taken out (`ExecutionProgram::masked`), sorted
    masked: &'d [u32],
    options: CostOptions,
    /// Selection sets compiled under `max`, by what they're compiled from
    compiled: AHashMap<SetKey<'d>, Arc<CompiledSelectionSetActualCostPlan>>,
    /// Compiling the fields of an abstract type's groups, which can share sub-selections.
    /// Nothing else compiles a selection set twice, so only then is it looked up.
    grouped: bool,
}

impl<'d> ActualCostWalk<'d> {
    fn selections(&self) -> Selections<'d> {
        Selections {
            doc: self.doc,
            schema: self.schema,
            masked: self.masked,
        }
    }

    fn new(
        doc: &'d Doc<'d>,
        schema: &'d SupergraphState<'d>,
        variables: ProgramVariables<'d>,
        masked: &'d [u32],
        options: CostOptions,
    ) -> Self {
        Self {
            doc,
            schema,
            variables,
            masked,
            options,
            compiled: Default::default(),
            grouped: false,
        }
    }

    /// `set` under `max`
    fn merged_set(
        &mut self,
        sets: &[Scoped<'d>],
        parent: &'d str,
        level: SetLevel,
    ) -> CompiledSelectionSetActualCostPlan {
        if !self.grouped {
            return self.set_by_type(sets, parent, level);
        }
        if sets.is_empty() {
            return Default::default();
        }
        let key = set_key(sets, parent);
        let compiled = match self.compiled.get(&key) {
            Some(compiled) => compiled.clone(),
            None => {
                let compiled = Arc::new(self.set_by_type(sets, parent, level));
                self.compiled.insert(key, compiled.clone());
                compiled
            }
        };
        CompiledSelectionSetActualCostPlan {
            items: vec![CompiledSelectionItemActualCostPlan::Shared(compiled)],
        }
    }

    fn set_by_type(
        &mut self,
        sets: &[Scoped<'d>],
        parent: &'d str,
        level: SetLevel,
    ) -> CompiledSelectionSetActualCostPlan {
        let SelectionGroups {
            shared,
            mut groups,
            fallback,
        } = self.selections().by_type(sets, parent, level);
        let Some(fallback) = fallback else {
            let fields = groups.pop().map(|group| group.fields).unwrap_or_default();
            return self.merged_fields(fields);
        };
        let grouped = std::mem::replace(&mut self.grouped, true);
        let mut group_by_type: Vec<(Box<str>, usize)> = Vec::new();
        for (i, group) in groups.iter().enumerate() {
            group_by_type.extend(group.types.iter().map(|ty| ((*ty).into(), i)));
        }
        group_by_type.sort_unstable();
        let per_type = CompiledTypeGroups {
            group_by_type: group_by_type.into(),
            groups: groups
                .into_iter()
                .map(|group| self.merged_fields(group.fields))
                .collect(),
            fallback: self.merged_fields(fallback),
        };
        let mut set = self.merged_fields(shared);
        self.grouped = grouped;
        set.items
            .push(CompiledSelectionItemActualCostPlan::PerType(Box::new(
                per_type,
            )));
        set
    }

    fn merged_fields(
        &mut self,
        fields: Vec<MergedField<'d>>,
    ) -> CompiledSelectionSetActualCostPlan {
        let items = fields
            .into_iter()
            .map(|merged| {
                let when = match merged.alternatives.as_slice() {
                    [] => CostGroup::new(),
                    [when] => self.variables.conditions(when),
                    any => {
                        let groups = any.iter().map(|when| self.variables.conditions(when));
                        vec![(CostVariable::AnyOf(groups.collect()), true)]
                    }
                };
                CompiledSelectionItemActualCostPlan::Field(self.field(
                    merged.key,
                    merged.field,
                    when,
                    &merged.sets,
                    merged.parent,
                ))
            })
            .collect();
        CompiledSelectionSetActualCostPlan { items }
    }

    /// `sets`, each read under its conditions, as one selection set: what the response has
    fn set(
        &mut self,
        sets: &[Scoped<'d>],
        parent: &'d str,
        level: SetLevel,
    ) -> CompiledSelectionSetActualCostPlan {
        if self.options.abstract_types == DemandControlAbstractTypes::Max {
            return self.merged_set(sets, parent, level);
        }
        let doc = self.doc;
        let selections = self.selections();
        let mut fields: DocFields = Vec::new();
        let mut fragments: DocFragments = Vec::new();
        for (on, set) in sets {
            selections.gather(set, parent, level, on, &mut fields, &mut fragments);
        }
        let mut items = Vec::with_capacity(fields.len() + fragments.len());
        for (key, copies) in fields {
            let when = self.variables.conditions(&copies[0].0);
            // the conditions are the field's own, so what's under it needs no more
            let sets: Vec<Scoped> = copies
                .iter()
                .map(|(_, f)| (ConditionGroup::default(), doc.set(f.set)))
                .collect();
            items.push(CompiledSelectionItemActualCostPlan::Field(self.field(
                key,
                copies[0].1,
                when,
                &sets,
                parent,
            )));
        }
        for (condition, sets) in fragments {
            items.push(CompiledSelectionItemActualCostPlan::InlineFragment(
                CompiledInlineFragmentActualCostPlan {
                    applies_to: (condition != parent).then(|| self.types_of(condition)),
                    child: self.set(&sets, condition, SetLevel::Nested),
                },
            ));
        }
        CompiledSelectionSetActualCostPlan { items }
    }

    /// The types a fragment on `condition` applies to: `... on Product` to a `Book`, and to a
    /// `Product` too, which is what a subgraph with `Product` as an `@interfaceObject` returns
    fn types_of(&self, condition: &str) -> AHashSet<String> {
        let possible = self.schema.all_possible_types(condition);
        let mut types: AHashSet<String> = possible
            .into_iter()
            .flatten()
            .map(|t| t.to_string())
            .collect();
        types.insert(condition.to_string());
        types
    }

    /// The plan of the response field `key`, there under `when`, with its copies' `sets`
    fn field(
        &mut self,
        key: &str,
        field: &'d DocField<'d>,
        when: CostGroup,
        sets: &[Scoped<'d>],
        parent: &'d str,
    ) -> CompiledFieldActualCostPlan {
        let doc = self.doc;
        // `__typename` is a String the parent type's `fields()` don't have. Read as an unknown
        // field it would cost what its parent does, but it's free.
        if field.name == "__typename" {
            return CompiledFieldActualCostPlan {
                response_key: key.to_string(),
                field_base_cost: 0,
                input_object_arguments: Vec::new(),
                return_type_cost: 0,
                list_depth: 0,
                when,
                child: Default::default(),
            };
        }

        let schema = self.schema;
        let definition = schema
            .definitions
            .get(parent)
            .and_then(|definition| definition.fields().get(field.name));
        let mut field_base_cost = 0;
        let mut input_object_arguments = Vec::new();
        let (return_type_name, list_depth) = if let Some(definition) = definition {
            field_base_cost = definition.cost().map_or(0, |cost| cost.weight);
            for arg in doc.args(field.args) {
                if let Some(cost) = definition.argument_cost(arg.name) {
                    field_base_cost = field_base_cost.saturating_add(cost.weight);
                }
                // `@cost` on input object fields counts too, like in the estimated cost.
                // It depends on the value, so it's worked out per request.
                if let Some(ty) = definition.argument_type(arg.name) {
                    if is_input_object_typed(ty, schema) {
                        let input_object_cost = self.options.default_costs.input_object;
                        let cost = InputCost::of(
                            &arg.value,
                            ty,
                            schema,
                            self.variables,
                            input_object_cost,
                        );
                        input_object_arguments.push(cost);
                    }
                }
            }
            let ty = &definition.field_type;
            (ty.inner(), ty.list_depth())
        } else {
            (parent, 0)
        };

        CompiledFieldActualCostPlan {
            response_key: key.to_string(),
            field_base_cost,
            input_object_arguments,
            return_type_cost: demand_control_definition_cost(
                schema,
                return_type_name,
                &self.options.default_costs,
            ),
            list_depth,
            when,
            child: self.set(sets, return_type_name, SetLevel::Nested),
        }
    }
}

/// Which selection set `gather` reads
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SetLevel {
    /// The operation's root, where the router answers `__schema` and `__type` itself, so they
    /// cost nothing
    Root,
    Nested,
}

impl SetLevel {
    /// Whether `field` costs nothing whatever comes back: the router answers it itself, or
    /// authorization or a plugin's filter took it out (its name's position is in `masked`)
    fn is_left_out(self, doc: &Doc, field: &DocField, masked: &[u32]) -> bool {
        if self == SetLevel::Root && (field.name == "__schema" || field.name == "__type") {
            return true;
        }
        let at = (field.name.as_ptr() as usize - doc.src.as_ptr() as usize) as u32;
        masked.binary_search(&at).is_ok()
    }
}

/// The `@include`/`@skip` variables of a selection, `None` when a literal `if:` (or a variable
/// in both) leaves it out
pub(crate) fn doc_conditions(doc: &Doc, dirs: &[DocDir]) -> Option<ConditionGroup> {
    let (mut include_if, mut skip_if) = (Vec::new(), Vec::new());
    for dir in dirs {
        let include = match dir.name {
            "include" => true,
            "skip" => false,
            _ => continue,
        };
        let Some(arg) = doc.args(dir.args).iter().find(|a| a.name == "if") else {
            continue;
        };
        match &arg.value {
            DocValue::Bool(b) if *b != include => return None,
            DocValue::Var(v) if include => include_if.push(v.to_string()),
            DocValue::Var(v) => skip_if.push(v.to_string()),
            _ => {}
        }
    }
    ConditionGroup::new(include_if, skip_if)
}

/// Counts what a response costs, with a compiled plan
struct ActualCostCounter<'a> {
    variables: &'a CoercedVariables,
    schema: &'a SupergraphState<'a>,
    input_object_cost: u64,
}

impl ActualCostCounter<'_> {
    fn set(&self, plan: &CompiledSelectionSetActualCostPlan, parent_value: &Value<'_>) -> u64 {
        plan.items.iter().fold(0_u64, |total, item| {
            let cost = match item {
                CompiledSelectionItemActualCostPlan::Field(field) => {
                    self.field(field, parent_value)
                }
                CompiledSelectionItemActualCostPlan::InlineFragment(fragment) => {
                    if !inline_fragment_applies(parent_value, fragment.applies_to.as_ref()) {
                        return total;
                    }
                    self.set(&fragment.child, parent_value)
                }
                CompiledSelectionItemActualCostPlan::PerType(per_type) => {
                    self.set(per_type.of(parent_value), parent_value)
                }
                CompiledSelectionItemActualCostPlan::Shared(set) => self.set(set, parent_value),
            };
            total.saturating_add(cost)
        })
    }

    fn field(&self, field: &CompiledFieldActualCostPlan, parent_value: &Value<'_>) -> u64 {
        if !field
            .when
            .iter()
            .all(|(var, wanted)| var.holds(self.variables) == *wanted)
        {
            return 0;
        }

        let field_base_cost =
            field
                .input_object_arguments
                .iter()
                .fold(field.field_base_cost, |cost, input| {
                    cost.saturating_add(input.eval(
                        self.schema,
                        self.variables,
                        self.input_object_cost,
                    ))
                });

        let value = parent_value
            .as_object()
            .and_then(|obj| response_object_get(obj, field.response_key.as_str()));

        if field.list_depth > 0 {
            let Some(Value::Array(items)) = value else {
                return field_base_cost;
            };
            return field_base_cost.saturating_add(self.list_items(field, items, field.list_depth));
        }

        match value {
            Some(value) if !value.is_null() => field_base_cost
                .saturating_add(field.return_type_cost)
                .saturating_add(self.set(&field.child, value)),
            _ => field_base_cost,
        }
    }

    /// The items of a list `depth` lists deep, like 2 for `[[Product]]`. Only the innermost
    /// items cost, the lists around them are free, and so is a `null`, in place of an inner list
    /// or of an item, like a `null` field outside a list.
    fn list_items(
        &self,
        field: &CompiledFieldActualCostPlan,
        items: &[Value<'_>],
        depth: usize,
    ) -> u64 {
        items.iter().fold(0_u64, |total, item| {
            let cost = match item {
                Value::Array(inner) if depth > 1 => self.list_items(field, inner, depth - 1),
                _ if depth > 1 => 0,
                Value::Null => 0,
                item => field
                    .return_type_cost
                    .saturating_add(self.set(&field.child, item)),
            };
            total.saturating_add(cost)
        })
    }
}

impl CompiledTypeGroups {
    /// The fields an object like `value` gets for its type
    fn of(&self, value: &Value<'_>) -> &CompiledSelectionSetActualCostPlan {
        let group = typename(value).and_then(|ty| {
            let at = self
                .group_by_type
                .binary_search_by(|(name, _)| (**name).cmp(ty));
            self.groups.get(self.group_by_type[at.ok()?].1)
        });
        group.unwrap_or(&self.fallback)
    }
}

fn inline_fragment_applies(
    parent_value: &Value<'_>,
    applies_to: Option<&AHashSet<String>>,
) -> bool {
    let Some(applies_to) = applies_to else {
        return true;
    };
    typename(parent_value).is_some_and(|typename| applies_to.contains(typename))
}

fn typename<'v>(value: &'v Value<'_>) -> Option<&'v str> {
    response_object_get(value.as_object()?, "__typename")?.as_str()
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
    let definitions = &supergraph_state.definitions;
    let Some(definition) = definitions.get(type_name) else {
        // built-in scalars aren't in the supergraph
        return match type_name {
            "String" | "Int" | "Float" | "Boolean" | "ID" => default_costs.scalar,
            _ => 0,
        };
    };

    let cost = definition.cost().map(|cost| cost.weight);
    match definition.kind {
        Kind::Object => cost.unwrap_or(1),
        // as costly as the costliest of its types that has a `@cost`, a type without one doesn't
        // count, 1 when none has one
        Kind::Interface | Kind::Union => supergraph_state
            .all_possible_types(type_name)
            .into_iter()
            .flatten()
            .filter_map(|type_name| Some(definitions.get(type_name)?.cost()?.weight))
            .max()
            .unwrap_or(1),
        Kind::Enum => cost.unwrap_or(default_costs.enum_value),
        Kind::Scalar => cost.unwrap_or(default_costs.scalar),
        Kind::InputObject => 0,
    }
}

#[cfg(test)]
mod tests {
    use crate::executor::variables::CoercedVariables;

    use super::{
        compile_actual_response_shape_cost_plan_from_doc, compile_actual_subgraph_cost_plan,
        estimate_actual_response_shape_cost_with_compiled_plan,
        estimate_actual_subgraph_response_cost_with_compiled_plan,
        CompiledSelectionItemActualCostPlan, CompiledSelectionSetActualCostPlan, CostOptions,
        DemandControlAbstractTypes, DemandControlDefaultCosts,
    };
    use crate::executor::program::Var;
    use crate::executor::response::value::Value;
    use crate::query_planner::{
        planner::plan_nodes::planning::PlanNode,
        state::supergraph_state::SupergraphState,
        tests::testkit::{read_supergraph, read_supergraph_state},
        PlannerSchemas,
    };

    /// The variables the operations here use, in the order of `CoercedVariables::unchecked`
    fn declared() -> Vec<Var> {
        ["a", "b", "c"].map(Var::new).into()
    }

    const FIXTURE: &str = "fixture/tests/abstract-types.supergraph.graphql";
    const ABSTRACT: &str = "fixture/tests/demand-control-abstract.supergraph.graphql";

    const SUM: CostOptions = with_types(DemandControlAbstractTypes::Sum);
    const MAX: CostOptions = with_types(DemandControlAbstractTypes::Max);

    const fn with_types(abstract_types: DemandControlAbstractTypes) -> CostOptions {
        CostOptions {
            default_costs: DemandControlDefaultCosts {
                mutation: 10,
                scalar: 0,
                enum_value: 0,
                input_object: 1,
            },
            abstract_types,
        }
    }

    fn response_shape_plan(
        supergraph: &SupergraphState,
        query: &str,
        options: CostOptions,
    ) -> super::CompiledResponseShapeActualCostPlan {
        let doc = crate::query_planner::planner::doc::parse(query).unwrap();
        compile_actual_response_shape_cost_plan_from_doc(
            &doc,
            None,
            "Query",
            supergraph,
            declared().as_slice().into(),
            &[],
            options,
        )
    }

    /// The actual cost of `query` for one `Book` and one `Magazine`, with the client's operation
    fn response_shape_cost(query: &str, options: CostOptions) -> u64 {
        let supergraph = read_supergraph_state(FIXTURE);
        let variables = CoercedVariables::unchecked(r#"{"a":true}"#);
        let json: sonic_rs::Value = sonic_rs::from_str(
            r#"{"products":[
              {"__typename":"Book","dimensions":{"size":"1"}},
              {"__typename":"Magazine","dimensions":{"size":"2"}}
            ]}"#,
        )
        .unwrap();
        estimate_actual_response_shape_cost_with_compiled_plan(
            &response_shape_plan(&supergraph, query, options),
            &Value::from(json.as_ref()),
            &variables,
            &supergraph,
        )
    }

    /// The actual cost of `query` for one `Book` and one `Magazine`, with the client's
    /// operation and with the subgraph's
    fn actual_costs(query: &str, options: CostOptions) -> (u64, u64) {
        let supergraph = read_supergraph_state(FIXTURE);
        let variables = CoercedVariables::unchecked(r#"{"a":true}"#);
        let json: sonic_rs::Value = sonic_rs::from_str(
            r#"{"products":[
              {"__typename":"Book","dimensions":{"size":"1"}},
              {"__typename":"Magazine","dimensions":{"size":"2"}}
            ]}"#,
        )
        .unwrap();
        let data = Value::from(json.as_ref());

        let by_response_shape = response_shape_cost(query, options);

        let sdl = read_supergraph(FIXTURE);
        let query_plan = PlannerSchemas::new(&sdl)
            .unwrap()
            .plan(query, &supergraph, 0)
            .unwrap();
        let Some(PlanNode::Fetch(fetch)) = query_plan.node() else {
            panic!("expected a single fetch, got {query_plan}");
        };
        let text = fetch.operation.document_str.to_string();
        let doc = crate::query_planner::planner::doc::parse(&text).unwrap();
        let plan = compile_actual_subgraph_cost_plan(
            &doc,
            "Query",
            &supergraph,
            declared().as_slice().into(),
            options,
        );
        let by_subgraph = estimate_actual_subgraph_response_cost_with_compiled_plan(
            &plan,
            &data,
            &variables,
            &supergraph,
        );

        (by_response_shape, by_subgraph)
    }

    /// `... on Product @include(if: $a)` stays on `Product`, the interface, and a `Book` is still
    /// a `Product`, so its fields count
    #[test]
    fn conditional_fragment_on_an_interface_counts_its_fields() {
        for options in [SUM, MAX] {
            let plain = actual_costs("{ products { dimensions { size } } }", options);
            assert_eq!(plain, (4, 4));
            assert_eq!(
                actual_costs(
                    "query($a: Boolean!) { products { ... on Product @include(if: $a) { dimensions { size } } } }",
                    options
                ),
                plain
            );
        }
    }

    /// What the plan from the parse does: a field written twice costs once, spreads count,
    /// fragments on the parent's type merge, literal conditions apply, introspection is out
    #[test]
    fn plan_from_the_parse_merges_like_the_response() {
        let query = "{ products { dimensions { size } } }";
        assert_eq!(response_shape_cost(query, SUM), 4);
        assert_eq!(response_shape_cost(query, MAX), 4);
        for query in [
            "{ products { dimensions { size } } products { dimensions { size } } }",
            "{ products { ...P } } fragment P on Product { dimensions { size } }",
            "{ ... on Query { products { dimensions { size } } } products { dimensions { size } } }",
            "{ products { dimensions { size } } x: products @skip(if: true) { dimensions { size } } }",
            "{ products @include(if: true) { dimensions { size } } __schema { queryType { name } } }",
            "{ products { ... on Book { dimensions { size } } ... on Book { dimensions { size } } ... on Magazine { dimensions { size } } } }",
        ] {
            assert_eq!(response_shape_cost(query, SUM), 4, "{query}");
            assert_eq!(response_shape_cost(query, MAX), 4, "{query}");
        }
    }

    /// A field authorization or a plugin's filter took out costs nothing, whatever comes back
    #[test]
    fn response_shape_leaves_out_masked_fields() {
        let supergraph = read_supergraph_state(FIXTURE);
        let query = "{ products { dimensions { size } } }";
        let doc = crate::query_planner::planner::doc::parse(query).unwrap();
        let cost = |masked: &[u32], options| {
            let plan = compile_actual_response_shape_cost_plan_from_doc(
                &doc,
                None,
                "Query",
                &supergraph,
                declared().as_slice().into(),
                masked,
                options,
            );
            let json: sonic_rs::Value = sonic_rs::from_str(
                r#"{"products":[{"__typename":"Book","dimensions":{"size":"1"}}]}"#,
            )
            .unwrap();
            estimate_actual_response_shape_cost_with_compiled_plan(
                &plan,
                &Value::from(json.as_ref()),
                &CoercedVariables::default(),
                &supergraph,
            )
        };
        for options in [SUM, MAX] {
            let all = cost(&[], options);
            let without = cost(&[query.find("dimensions").unwrap() as u32], options);
            assert!(without < all, "{without} vs {all}");
        }
    }

    /// A `@fromContext` request sent in waves answers under `_entities_0`, `_entities_1`, ...:
    /// those entities cost like the ones under `_entities`
    #[test]
    fn entities_answered_per_wave_cost() {
        let supergraph = read_supergraph_state(FIXTURE);
        let doc = crate::query_planner::planner::doc::parse(
            "query($r: [_Any!]!) { _entities(representations: $r) { ... on Book { dimensions { size } } } }",
        )
        .unwrap();
        let plan = compile_actual_subgraph_cost_plan(
            &doc,
            "Query",
            &supergraph,
            declared().as_slice().into(),
            Default::default(),
        );
        let cost = |data: &str| {
            let json: sonic_rs::Value = sonic_rs::from_str(data).unwrap();
            estimate_actual_subgraph_response_cost_with_compiled_plan(
                &plan,
                &Value::from(json.as_ref()),
                &CoercedVariables::default(),
                &supergraph,
            )
        };
        let book = r#"{"__typename":"Book","dimensions":{"size":"1"}}"#;
        let one = cost(&format!(r#"{{"_entities":[{book},{book}]}}"#));
        assert!(one > 0);
        assert_eq!(
            cost(&format!(
                r#"{{"_entities_0":[{book}],"_entities_1":[{book}]}}"#
            )),
            one
        );
        assert_eq!(cost(&format!(r#"{{"_entities_x":[{book}]}}"#)), 0);
    }

    /// A field under a fragment that's off isn't in the response, so its `@cost` isn't charged,
    /// in either way of counting
    #[test]
    fn fields_under_a_fragment_that_is_off_cost_nothing() {
        let supergraph = SupergraphState::new(
            &crate::sdl::parse(
                r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { users: [User] nodes: [Node] me: User }
interface Node @join__type(graph: A) { id: ID! }
type User implements Node @join__implements(graph: A, interface: "Node") @join__type(graph: A, key: "id") {
  id: ID!
  score: Int @cost(weight: 5)
}
"#,
            )
            .unwrap(),
        );
        // `$a` false, `$b` true: every fragment below is off. `$c` true
        let variables = CoercedVariables::unchecked(r#"{"a":false,"b":true,"c":true}"#);
        let cost = |plan: &dyn Fn(&crate::query_planner::planner::doc::Doc) -> u64, text: &str| {
            plan(&crate::query_planner::planner::doc::parse(text).unwrap())
        };
        let json: sonic_rs::Value = sonic_rs::from_str(
            r#"{"users":[{"id":"1"},{"id":"2"}],"nodes":[{"__typename":"User","id":"1"}]}"#,
        )
        .unwrap();
        let data = Value::from(json.as_ref());
        let by_response_shape = |doc: &crate::query_planner::planner::doc::Doc| {
            let plan = compile_actual_response_shape_cost_plan_from_doc(
                doc,
                None,
                "Query",
                &supergraph,
                declared().as_slice().into(),
                &[],
                Default::default(),
            );
            estimate_actual_response_shape_cost_with_compiled_plan(
                &plan,
                &data,
                &variables,
                &supergraph,
            )
        };
        for query in [
            "query($a: Boolean!) { users { ... @include(if: $a) { score } id } }",
            "query($b: Boolean!) { users { ... @skip(if: $b) { s: score score } id } }",
            "query($a: Boolean!) { users { ...F @include(if: $a) id } } fragment F on User { score }",
            "query($a: Boolean!) { users { ... on User @include(if: $a) { ... { score } } id } }",
            // what's under a copy that's off isn't there, even when another copy is
            "query($a: Boolean!) { users @include(if: $a) { id score } users { id } }",
        ] {
            assert_eq!(cost(&by_response_shape, query), 2, "{query}");
        }
        // copies under different conditions count apart, each when it's on: 2 users, their
        // score twice (22), and the users twice too (24)
        for (query, expected) in [
            (
                "query($c: Boolean!) { users { ... @include(if: $c) { score } score id } }",
                22,
            ),
            (
                "query($c: Boolean!) { users @include(if: $c) { score } users { score } }",
                24,
            ),
        ] {
            assert_eq!(cost(&by_response_shape, query), expected, "{query}");
        }
        let json: sonic_rs::Value = sonic_rs::from_str(r#"{"me":{"id":"1"}}"#).unwrap();
        let me = Value::from(json.as_ref());
        let plan = compile_actual_response_shape_cost_plan_from_doc(
            &crate::query_planner::planner::doc::parse(
                "query($c: Boolean!) { me @include(if: $c) { id } me { id } }",
            )
            .unwrap(),
            None,
            "Query",
            &supergraph,
            declared().as_slice().into(),
            &[],
            Default::default(),
        );
        assert_eq!(
            estimate_actual_response_shape_cost_with_compiled_plan(
                &plan,
                &me,
                &variables,
                &supergraph
            ),
            2
        );
        // a fragment on another type than its parent's
        assert_eq!(
            cost(
                &by_response_shape,
                "query($a: Boolean!) { nodes { id ... on User @include(if: $a) { score } } }"
            ),
            1
        );

        let json: sonic_rs::Value = sonic_rs::from_str(
            r#"{"_entities":[{"__typename":"User","id":"1"},{"__typename":"User","id":"2"}]}"#,
        )
        .unwrap();
        let data = Value::from(json.as_ref());
        let by_subgraph = |doc: &crate::query_planner::planner::doc::Doc| {
            let plan = compile_actual_subgraph_cost_plan(
                doc,
                "Query",
                &supergraph,
                declared().as_slice().into(),
                Default::default(),
            );
            estimate_actual_subgraph_response_cost_with_compiled_plan(
                &plan,
                &data,
                &variables,
                &supergraph,
            )
        };
        assert_eq!(
            cost(
                &by_subgraph,
                "query($r:[_Any!]!,$a:Boolean!){_entities(representations:$r){...on User{id ...@include(if:$a){score}}}}"
            ),
            2
        );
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

        // the Point's `type` counts once either way, the Polygon's only when `$a` is true
        let query = "query($a: Boolean!) {
          channels { geoLocation { type @include(if: $a) ... on Point { __typename type coordinates } } }
        }";
        field_selected_twice(Max, query, Some(true), 2 + 2 + 2 + 1);
        field_selected_twice(Max, query, Some(false), 2 + 2 + 2);
    }

    /// Under `max`, fragments that repeat fields at every level compile to a plan that grows
    /// with the depth, each level adding as much, not to one that grows exponentially
    #[test]
    fn nested_overlapping_fragments_compile_linearly() {
        /// How many selection sets the plan holds, a shared one counted once
        fn sets(
            set: &CompiledSelectionSetActualCostPlan,
            seen: &mut ahash::AHashSet<*const CompiledSelectionSetActualCostPlan>,
        ) -> usize {
            let items = set.items.iter().map(|item| match item {
                CompiledSelectionItemActualCostPlan::Field(field) => sets(&field.child, seen),
                CompiledSelectionItemActualCostPlan::InlineFragment(f) => sets(&f.child, seen),
                CompiledSelectionItemActualCostPlan::PerType(per_type) => {
                    let groups = per_type.groups.iter().chain([&per_type.fallback]);
                    groups.map(|group| sets(group, seen)).sum()
                }
                CompiledSelectionItemActualCostPlan::Shared(shared) => {
                    if !seen.insert(std::sync::Arc::as_ptr(shared)) {
                        return 0;
                    }
                    sets(shared, seen)
                }
            });
            1 + items.sum::<usize>()
        }

        let level = "id ... on NodeA { id @include(if: $a) next { id } } ... on NodeB { id @include(if: $a) next { id } }";
        let supergraph = read_supergraph_state(ABSTRACT);
        let size = |depth: usize| {
            let mut query = format!("query($a: Boolean!) {{ node {{ {level} NEXT }} }}");
            for _ in 0..depth {
                query = query.replace("NEXT", &format!("next {{ {level} NEXT }}"));
            }
            let query = query.replace("NEXT", "");
            let plan = response_shape_plan(&supergraph, &query, MAX);
            sets(&plan.root, &mut Default::default())
        };
        assert_eq!(size(12) - size(11), size(11) - size(10));
    }

    /// A fragment that's skipped costs nothing, `bbox` costs 5 on a `Point`
    #[test]
    fn a_skipped_fragment_costs_nothing() {
        use DemandControlAbstractTypes::{Max, Sum};
        let query = "query($a: Boolean!) {
          channels { geoLocation { __typename ... on Point @include(if: $a) { bbox } } }
        }";
        for abstract_types in [Sum, Max] {
            // 2 channels + 2 geoLocations
            field_selected_twice(abstract_types, query, Some(false), 2 + 2);
            // and the Point's `bbox`, missing from the response, so only its own cost
            field_selected_twice(abstract_types, query, Some(true), 2 + 2 + 5);
        }
    }

    /// The actual cost of `query` for a `Point` and a `Polygon`, with `$a` as `a`, the client's
    /// operation and the subgraph's
    fn field_selected_twice(
        abstract_types: DemandControlAbstractTypes,
        query: &str,
        a: Option<bool>,
        expected: u64,
    ) {
        let options = CostOptions {
            default_costs: sonic_rs::from_str(r#"{ "scalar": 1 }"#).unwrap(),
            abstract_types,
        };
        let supergraph = read_supergraph_state(ABSTRACT);
        let variables = a.map_or("{}".to_string(), |a| format!(r#"{{"a":{a}}}"#));
        let variables = CoercedVariables::unchecked(&variables);
        let json: sonic_rs::Value = sonic_rs::from_str(
            r#"{"channels":[
              {"geoLocation":{"__typename":"Point","type":"Point","coordinates":"1,2"}},
              {"geoLocation":{"__typename":"Polygon","type":"Polygon"}}
            ]}"#,
        )
        .unwrap();
        let data = Value::from(json.as_ref());
        let plan = response_shape_plan(&supergraph, query, options);
        assert_eq!(
            estimate_actual_response_shape_cost_with_compiled_plan(
                &plan,
                &data,
                &variables,
                &supergraph
            ),
            expected
        );

        let query_plan = PlannerSchemas::new(&read_supergraph(ABSTRACT))
            .unwrap()
            .plan(query, &supergraph, 0)
            .unwrap();
        let Some(PlanNode::Fetch(fetch)) = query_plan.node() else {
            panic!("expected a single fetch, got {query_plan}");
        };
        let text = fetch.operation.document_str.to_string();
        let plan = compile_actual_subgraph_cost_plan(
            &crate::query_planner::planner::doc::parse(&text).unwrap(),
            "Query",
            &supergraph,
            declared().as_slice().into(),
            options,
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
        let supergraph =
            read_supergraph_state("fixture/tests/nested-entity-lists.supergraph.graphql");
        let cost = |query: &str, data: &str| {
            let plan = response_shape_plan(&supergraph, query, Default::default());
            let json: sonic_rs::Value = sonic_rs::from_str(data).unwrap();
            estimate_actual_response_shape_cost_with_compiled_plan(
                &plan,
                &Value::from(json.as_ref()),
                &CoercedVariables::default(),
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
