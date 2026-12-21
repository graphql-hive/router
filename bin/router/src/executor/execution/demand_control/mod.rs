use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use crate::config::demand_control::{
    DemandControlActualCostMode, DemandControlExposeHeadersConfig, DemandControlMode,
};
use crate::executor::plugins::hooks::on_supergraph_load::SupergraphSnapshot;
use crate::fast_exec::ExecutionProgram;
use crate::pipeline::demand_control::formula::{
    client_conditions, is_input_object_typed, CostGroup, CostVariable, InputCost,
};
use crate::query_planner::planner::doc::{
    Dir as DocDir, Doc, Field as DocField, Sel as DocSel, Ty, Value as DocValue,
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

use crate::executor::{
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
}

#[derive(Debug)]
pub struct CompiledResponseShapeActualCostPlan {
    root: CompiledSelectionSetActualCostPlan,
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

impl CompiledSubgraphActualCostPlan {
    /// Swap the conditions on the router's own variables, which the compile step read as the
    /// client's, for what the program defines them as.
    pub(crate) fn resolve_variables(&mut self, program: &ExecutionProgram) {
        match &mut self.root {
            CompiledActualCostRootPlan::SelectionSet(set) => set.resolve_variables(program),
            CompiledActualCostRootPlan::EntityGroups(groups) => {
                for plan in groups
                    .iter_mut()
                    .flat_map(|g| g.entity_plans_by_type.values_mut())
                {
                    plan.selections.resolve_variables(program);
                }
            }
        }
    }
}

impl CompiledSelectionSetActualCostPlan {
    fn resolve_variables(&mut self, program: &ExecutionProgram) {
        for item in &mut self.items {
            let child = match item {
                CompiledSelectionItemActualCostPlan::Field(field) => {
                    for (var, _) in &mut field.when {
                        let CostVariable::Client(name) = var else {
                            continue;
                        };
                        if let Some(resolved) = CostVariable::router_variable(program, name) {
                            *var = resolved;
                        }
                    }
                    &mut field.child
                }
                CompiledSelectionItemActualCostPlan::InlineFragment(fragment) => {
                    &mut fragment.child
                }
            };
            child.resolve_variables(program);
        }
    }
}

#[derive(Debug)]
enum CompiledSelectionItemActualCostPlan {
    Field(CompiledFieldActualCostPlan),
    InlineFragment(CompiledInlineFragmentActualCostPlan),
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
) -> CompiledSubgraphActualCostPlan {
    let Some(op) = doc.ops.first() else {
        return CompiledSubgraphActualCostPlan {
            root: CompiledActualCostRootPlan::SelectionSet(Default::default()),
        };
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
        return CompiledSubgraphActualCostPlan {
            root: CompiledActualCostRootPlan::SelectionSet(doc_set_plan(
                doc,
                &[(ConditionGroup::default(), doc.set(op.set))],
                root_type_name,
                SetLevel::Nested,
                supergraph_state,
                &[],
            )),
        };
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
                        type_cost: demand_control_definition_cost(supergraph_state, ty),
                        selections: doc_set_plan(
                            doc,
                            &[(ConditionGroup::default(), doc.set(field.set))],
                            ty,
                            SetLevel::Nested,
                            supergraph_state,
                            &[],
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
    CompiledSubgraphActualCostPlan {
        root: CompiledActualCostRootPlan::EntityGroups(groups),
    }
}

pub fn estimate_actual_subgraph_response_cost_with_compiled_plan(
    plan: &CompiledSubgraphActualCostPlan,
    response_data: &Value<'_>,
    variable_values: &Option<HashMap<String, sonic_rs::Value>>,
    supergraph: &SupergraphState,
) -> u64 {
    match &plan.root {
        CompiledActualCostRootPlan::SelectionSet(selection_set) => {
            evaluate_selection_set_actual_cost_plan(
                selection_set,
                response_data,
                variable_values,
                supergraph,
            )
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
                    total = total.saturating_add(evaluate_selection_set_actual_cost_plan(
                        &entity_plan.selections,
                        entity,
                        variable_values,
                        supergraph,
                    ));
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
    evaluate_selection_set_actual_cost_plan(&plan.root, response_data, variable_values, supergraph)
}

fn fragment_plan(
    parent_type_name: &str,
    type_condition: &str,
    supergraph_state: &SupergraphState,
    child: impl FnOnce(&str) -> CompiledSelectionSetActualCostPlan,
) -> CompiledInlineFragmentActualCostPlan {
    CompiledInlineFragmentActualCostPlan {
        applies_to: (type_condition != parent_type_name).then(|| {
            // `... on Product` applies to a `Book`, and to a `Product` too, which
            // is what a subgraph with `Product` as an `@interfaceObject` returns
            let mut types: AHashSet<String> = supergraph_state
                .all_possible_types(type_condition)
                .into_iter()
                .flatten()
                .map(|t| t.to_string())
                .collect();
            types.insert(type_condition.to_string());
            types
        }),
        child: child(type_condition),
    }
}

/// A field's plan; `child` compiles what's under it, given the field's type
fn field_plan<'v>(
    parent_type_name: &str,
    field_name: &str,
    response_key: &str,
    arguments: impl Iterator<Item = (&'v str, &'v DocValue<'v>)>,
    when: CostGroup,
    supergraph_state: &SupergraphState,
    child: impl FnOnce(&str) -> CompiledSelectionSetActualCostPlan,
) -> CompiledFieldActualCostPlan {
    // `__typename` is a built-in introspection field returning String. It
    // never appears in the parent type's `fields()` map, so the generic
    // fallback below would compute `return_type_cost = dc_type_cost(parent)`
    // (e.g. 1 for an interface/union/object), which would wrongly inflate
    // the actual cost. Treat it as a free scalar.
    if field_name == "__typename" {
        return CompiledFieldActualCostPlan {
            response_key: response_key.to_string(),
            field_base_cost: 0,
            input_object_arguments: Vec::new(),
            return_type_cost: 0,
            list_depth: 0,
            when,
            child: CompiledSelectionSetActualCostPlan { items: Vec::new() },
        };
    }

    let field_def = supergraph_state
        .definitions
        .get(parent_type_name)
        .and_then(|definition| definition.fields().get(field_name));

    let mut input_object_arguments = Vec::new();
    let (return_type_name, field_type, field_base_cost) = if let Some(definition) = field_def {
        let mut base = definition.cost().map(|cost| cost.weight).unwrap_or(0);

        for (key, value) in arguments {
            if let Some(cost) = definition.argument_cost(key) {
                base = base.saturating_add(cost.weight);
            }
            // `@cost` on input object fields counts too, like in the estimated cost.
            // It depends on the value, so it's worked out per request.
            if let Some(arg_type) = definition.argument_type(key) {
                if is_input_object_typed(arg_type, supergraph_state) {
                    input_object_arguments.push(InputCost::of(value, arg_type, supergraph_state));
                }
            }
        }

        (definition.field_type.inner(), &definition.field_type, base)
    } else {
        (parent_type_name, &Ty::Named(parent_type_name), 0)
    };

    CompiledFieldActualCostPlan {
        response_key: response_key.to_string(),
        field_base_cost,
        input_object_arguments,
        return_type_cost: demand_control_definition_cost(supergraph_state, return_type_name),
        list_depth: field_type.list_depth(),
        when,
        child: child(return_type_name),
    }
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
    // name positions of the fields authorization or a plugin's filter took out, sorted
    masked: &[u32],
) -> CompiledResponseShapeActualCostPlan {
    let root = doc
        .ops
        .iter()
        .find(|op| operation_name.is_none() || op.name == operation_name)
        .map(|op| {
            doc_set_plan(
                doc,
                &[(ConditionGroup::default(), doc.set(op.set))],
                root_type_name,
                SetLevel::Root,
                supergraph_state,
                masked,
            )
        })
        .unwrap_or_default();
    CompiledResponseShapeActualCostPlan { root }
}

/// The fields of one selection set by response key and conditions, each copy with them
pub(crate) type DocFields<'d> = Vec<(&'d str, Vec<(ConditionGroup, &'d DocField<'d>)>)>;
/// Fragments by type, each set with its conditions
pub(crate) type DocFragments<'d> = Vec<(&'d str, Vec<(ConditionGroup, &'d [DocSel])>)>;

/// `sets`, each read under its conditions, as one selection set: what the response has
fn doc_set_plan<'d>(
    doc: &'d Doc<'d>,
    sets: &[(ConditionGroup, &'d [DocSel])],
    parent: &str,
    level: SetLevel,
    supergraph_state: &SupergraphState,
    // name positions of fields taken out (`ExecutionProgram::masked`), sorted
    masked: &[u32],
) -> CompiledSelectionSetActualCostPlan {
    let mut fields: DocFields = Vec::new();
    let mut fragments: DocFragments = Vec::new();
    for (on, set) in sets {
        gather(
            doc,
            set,
            parent,
            level,
            on,
            &mut fields,
            &mut fragments,
            masked,
        );
    }
    let mut items = Vec::with_capacity(fields.len() + fragments.len());
    for (key, mut copies) in fields {
        let field = copies[0].1;
        let arguments = doc.args(field.args);
        // every copy has the same conditions: the field's own, so what's under it needs no more
        let when = client_conditions(std::mem::take(&mut copies[0].0));
        let child_sets: Vec<_> = copies
            .into_iter()
            .map(|(_, f)| (ConditionGroup::default(), doc.set(f.set)))
            .collect();
        items.push(CompiledSelectionItemActualCostPlan::Field(field_plan(
            parent,
            field.name,
            key,
            arguments.iter().map(|a| (a.name, &a.value)),
            when,
            supergraph_state,
            |ty| {
                doc_set_plan(
                    doc,
                    &child_sets,
                    ty,
                    SetLevel::Nested,
                    supergraph_state,
                    masked,
                )
            },
        )));
    }
    for (condition, sets) in fragments {
        items.push(CompiledSelectionItemActualCostPlan::InlineFragment(
            fragment_plan(parent, condition, supergraph_state, |ty| {
                doc_set_plan(doc, &sets, ty, SetLevel::Nested, supergraph_state, masked)
            }),
        ));
    }
    CompiledSelectionSetActualCostPlan { items }
}

/// Which selection set `gather` reads
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SetLevel {
    /// The operation's root, where the router answers `__schema` and `__type` itself, so they
    /// cost nothing
    Root,
    Nested,
}

/// The selections of `sels` the way the response has them: fields by response key and
/// conditions (copies under different conditions count apart, like each copy's own), a fragment
/// on `parent`'s own type (or on no type) merged into it, other fragments by type. Each field
/// and fragment set keeps its conditions: `on`, its fragments' `@include`/`@skip` and its own.
/// A literal condition that leaves a selection out drops it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn gather<'d>(
    doc: &'d Doc<'d>,
    sels: &'d [DocSel],
    parent: &str,
    level: SetLevel,
    on: &ConditionGroup,
    fields: &mut DocFields<'d>,
    fragments: &mut DocFragments<'d>,
    masked: &[u32],
) {
    for &sel in sels {
        let Some(own) = doc_conditions(doc, doc.sel_dirs(sel)) else {
            continue;
        };
        // `@include(if: $a)` inside `@skip(if: $a)` is never there
        let Some(when) = on.and(&own) else {
            continue;
        };
        let (condition, inner) = match sel {
            DocSel::Field(i) => {
                let field = &doc.fields[i as usize];
                if level == SetLevel::Root && (field.name == "__schema" || field.name == "__type") {
                    continue;
                }
                // authorization or a plugin's filter took it out: nothing comes back to count
                let at = (field.name.as_ptr() as usize - doc.src.as_ptr() as usize) as u32;
                if masked.binary_search(&at).is_ok() {
                    continue;
                }
                let key = field.alias.unwrap_or(field.name);
                match fields
                    .iter_mut()
                    .find(|(k, copies)| *k == key && copies[0].0 == when)
                {
                    Some((_, copies)) => copies.push((when, field)),
                    None => fields.push((key, vec![(when, field)])),
                }
                continue;
            }
            DocSel::Inline(i) => {
                let inline = &doc.inlines[i as usize];
                (inline.cond, doc.set(inline.set))
            }
            DocSel::Spread(i) => {
                let name = doc.spreads[i as usize].name;
                let Some(fragment) = doc.frags.iter().rfind(|f| f.name == name) else {
                    continue;
                };
                (Some(fragment.cond), doc.set(fragment.set))
            }
        };
        match condition.filter(|c| *c != parent) {
            None => gather(doc, inner, parent, level, &when, fields, fragments, masked),
            Some(c) => match fragments.iter_mut().find(|(t, _)| *t == c) {
                Some((_, sets)) => sets.push((when, inner)),
                None => fragments.push((c, vec![(when, inner)])),
            },
        }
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

fn evaluate_selection_set_actual_cost_plan(
    plan: &CompiledSelectionSetActualCostPlan,
    parent_value: &Value<'_>,
    variable_values: &Option<HashMap<String, sonic_rs::Value>>,
    supergraph: &SupergraphState,
) -> u64 {
    let mut total_cost = 0_u64;

    for item in &plan.items {
        match item {
            CompiledSelectionItemActualCostPlan::Field(field) => {
                total_cost = total_cost.saturating_add(evaluate_field_actual_cost_plan(
                    field,
                    parent_value,
                    variable_values,
                    supergraph,
                ));
            }
            CompiledSelectionItemActualCostPlan::InlineFragment(fragment) => {
                if !inline_fragment_applies(parent_value, fragment.applies_to.as_ref()) {
                    continue;
                }

                total_cost = total_cost.saturating_add(evaluate_selection_set_actual_cost_plan(
                    &fragment.child,
                    parent_value,
                    variable_values,
                    supergraph,
                ));
            }
        }
    }

    total_cost
}

fn evaluate_field_actual_cost_plan(
    field: &CompiledFieldActualCostPlan,
    parent_value: &Value<'_>,
    variable_values: &Option<HashMap<String, sonic_rs::Value>>,
    supergraph: &SupergraphState,
) -> u64 {
    if !field
        .when
        .iter()
        .all(|(var, wanted)| var.holds(variable_values) == *wanted)
    {
        return 0;
    }

    let field_base_cost = field
        .input_object_arguments
        .iter()
        .fold(field.field_base_cost, |cost, input| {
            cost.saturating_add(input.eval(supergraph, variable_values))
        });

    let value = parent_value
        .as_object()
        .and_then(|obj| response_object_get(obj, field.response_key.as_str()));

    if field.list_depth > 0 {
        let Some(Value::Array(items)) = value else {
            return field_base_cost;
        };

        return field_base_cost.saturating_add(evaluate_list_items_actual_cost(
            field,
            items,
            field.list_depth,
            variable_values,
            supergraph,
        ));
    }

    let Some(value) = value else {
        return field_base_cost;
    };

    if value.is_null() {
        return field_base_cost;
    }

    let child =
        evaluate_selection_set_actual_cost_plan(&field.child, value, variable_values, supergraph);

    field_base_cost
        .saturating_add(field.return_type_cost)
        .saturating_add(child)
}

/// The items of a list `depth` lists deep, like 2 for `[[Product]]`. Only the innermost items
/// cost, the lists around them are free, and so is a `null`, in place of an inner list or of an
/// item, like a `null` field outside a list.
fn evaluate_list_items_actual_cost(
    field: &CompiledFieldActualCostPlan,
    items: &[Value<'_>],
    depth: usize,
    variable_values: &Option<HashMap<String, sonic_rs::Value>>,
    supergraph: &SupergraphState,
) -> u64 {
    items.iter().fold(0_u64, |total, item| {
        let cost = match item {
            Value::Array(inner) if depth > 1 => evaluate_list_items_actual_cost(
                field,
                inner,
                depth - 1,
                variable_values,
                supergraph,
            ),
            _ if depth > 1 => 0,
            Value::Null => 0,
            item => field
                .return_type_cost
                .saturating_add(evaluate_selection_set_actual_cost_plan(
                    &field.child,
                    item,
                    variable_values,
                    supergraph,
                )),
        };
        total.saturating_add(cost)
    })
}

fn inline_fragment_applies(
    parent_value: &Value<'_>,
    applies_to: Option<&AHashSet<String>>,
) -> bool {
    let Some(applies_to) = applies_to else {
        return true;
    };
    parent_value
        .as_object()
        .and_then(|obj| response_object_get(obj, "__typename"))
        .and_then(|value| value.as_str())
        .is_some_and(|typename| applies_to.contains(typename))
}

#[inline]
fn response_object_get<'a>(obj: &'a [(&'a str, Value<'a>)], key: &str) -> Option<&'a Value<'a>> {
    obj.iter().find(|(k, _)| *k == key).map(|(_, v)| v)
}

pub fn demand_control_definition_cost(supergraph_state: &SupergraphState, type_name: &str) -> u64 {
    let Some(definition) = supergraph_state.definitions.get(type_name) else {
        return 0;
    };

    let cost = definition.cost().map(|cost| cost.weight);
    match definition.kind {
        Kind::Object => cost.unwrap_or(1),
        Kind::Interface | Kind::Union => 1,
        Kind::Enum | Kind::Scalar => cost.unwrap_or(0),
        Kind::InputObject => 0,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{
        compile_actual_response_shape_cost_plan_from_doc, compile_actual_subgraph_cost_plan,
        estimate_actual_response_shape_cost_with_compiled_plan,
        estimate_actual_subgraph_response_cost_with_compiled_plan,
    };
    use crate::executor::response::value::Value;
    use crate::query_planner::{
        fast::PlannerSchemas,
        planner::plan_nodes::planning::PlanNode,
        state::supergraph_state::SupergraphState,
        tests::testkit::{read_supergraph, read_supergraph_state},
    };

    const FIXTURE: &str = "fixture/tests/abstract-types.supergraph.graphql";

    fn response_shape_plan(
        supergraph: &SupergraphState,
        query: &str,
    ) -> super::CompiledResponseShapeActualCostPlan {
        let doc = crate::query_planner::planner::doc::parse(query).unwrap();
        compile_actual_response_shape_cost_plan_from_doc(&doc, None, "Query", supergraph, &[])
    }

    /// The actual cost of `query` for one `Book` and one `Magazine`, with the client's operation
    fn response_shape_cost(query: &str) -> u64 {
        let supergraph = read_supergraph_state(FIXTURE);
        let variables = Some(HashMap::from([("v".to_string(), sonic_rs::json!(true))]));
        let json: sonic_rs::Value = sonic_rs::from_str(
            r#"{"products":[
              {"__typename":"Book","dimensions":{"size":"1"}},
              {"__typename":"Magazine","dimensions":{"size":"2"}}
            ]}"#,
        )
        .unwrap();
        estimate_actual_response_shape_cost_with_compiled_plan(
            &response_shape_plan(&supergraph, query),
            &Value::from(json.as_ref()),
            &variables,
            &supergraph,
        )
    }

    /// The actual cost of `query` for one `Book` and one `Magazine`, with the client's
    /// operation and with the subgraph's
    fn actual_costs(query: &str) -> (u64, u64) {
        let supergraph = read_supergraph_state(FIXTURE);
        let variables = Some(HashMap::from([("v".to_string(), sonic_rs::json!(true))]));
        let json: sonic_rs::Value = sonic_rs::from_str(
            r#"{"products":[
              {"__typename":"Book","dimensions":{"size":"1"}},
              {"__typename":"Magazine","dimensions":{"size":"2"}}
            ]}"#,
        )
        .unwrap();
        let data = Value::from(json.as_ref());

        let by_response_shape = response_shape_cost(query);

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
        let plan = compile_actual_subgraph_cost_plan(&doc, "Query", &supergraph);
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
        let plain = actual_costs("{ products { dimensions { size } } }");
        assert_eq!(plain, (4, 4));
        assert_eq!(
            actual_costs(
                "query($v: Boolean!) { products { ... on Product @include(if: $v) { dimensions { size } } } }"
            ),
            plain
        );
    }

    /// What the plan from the parse does: a field written twice costs once, spreads count,
    /// fragments on the parent's type merge, literal conditions apply, introspection is out
    #[test]
    fn plan_from_the_parse_merges_like_the_response() {
        let plain = response_shape_cost("{ products { dimensions { size } } }");
        assert_eq!(plain, 4);
        for query in [
            "{ products { dimensions { size } } products { dimensions { size } } }",
            "{ products { ...P } } fragment P on Product { dimensions { size } }",
            "{ ... on Query { products { dimensions { size } } } products { dimensions { size } } }",
            "{ products { dimensions { size } } x: products @skip(if: true) { dimensions { size } } }",
            "{ products @include(if: true) { dimensions { size } } __schema { queryType { name } } }",
            "{ products { ... on Book { dimensions { size } } ... on Book { dimensions { size } } ... on Magazine { dimensions { size } } } }",
        ] {
            assert_eq!(response_shape_cost(query), plain, "{query}");
        }
    }

    /// A field authorization or a plugin's filter took out costs nothing, whatever comes back
    #[test]
    fn response_shape_leaves_out_masked_fields() {
        let supergraph = read_supergraph_state(FIXTURE);
        let query = "{ products { dimensions { size } } }";
        let doc = crate::query_planner::planner::doc::parse(query).unwrap();
        let cost = |masked: &[u32]| {
            let plan = compile_actual_response_shape_cost_plan_from_doc(
                &doc,
                None,
                "Query",
                &supergraph,
                masked,
            );
            let json: sonic_rs::Value = sonic_rs::from_str(
                r#"{"products":[{"__typename":"Book","dimensions":{"size":"1"}}]}"#,
            )
            .unwrap();
            estimate_actual_response_shape_cost_with_compiled_plan(
                &plan,
                &Value::from(json.as_ref()),
                &None,
                &supergraph,
            )
        };
        let all = cost(&[]);
        let without = cost(&[query.find("dimensions").unwrap() as u32]);
        assert!(without < all, "{without} vs {all}");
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
        let plan = compile_actual_subgraph_cost_plan(&doc, "Query", &supergraph);
        let cost = |data: &str| {
            let json: sonic_rs::Value = sonic_rs::from_str(data).unwrap();
            estimate_actual_subgraph_response_cost_with_compiled_plan(
                &plan,
                &Value::from(json.as_ref()),
                &None,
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
        let variables = Some(HashMap::from([
            ("a".to_string(), sonic_rs::json!(false)),
            ("b".to_string(), sonic_rs::json!(true)),
            ("c".to_string(), sonic_rs::json!(true)),
        ]));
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
                &[],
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
            &[],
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
            let plan = compile_actual_subgraph_cost_plan(doc, "Query", &supergraph);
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

    /// Every `Product` in `[[Product]]` costs, and so do its own `reviews`, not every inner list
    #[test]
    fn list_of_lists_costs_every_object() {
        let supergraph =
            read_supergraph_state("fixture/tests/nested-entity-lists.supergraph.graphql");
        let cost = |query: &str, data: &str| {
            let plan = response_shape_plan(&supergraph, query);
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
