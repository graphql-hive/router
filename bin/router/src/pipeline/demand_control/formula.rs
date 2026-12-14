use crate::config::demand_control::{DemandControlAbstractTypes, DemandControlDefaultCosts};
use crate::executor::execution::demand_control::demand_control_definition_cost;
use crate::executor::execution::demand_control::merged_selection::{
    fast_shape, group_selections, with_plain_field, Conditions, FastShape, FieldRef, MergedField,
    PlainSelection, Scoped, SelectionGroups,
};
use crate::executor::execution::demand_control::CompiledActualCostPlan;
use crate::executor::execution::demand_control::DemandControlEvaluation;
use crate::executor::execution::plan::{CoerceVariablesPayload, VariablesMap};
use crate::query_planner::federation_spec::demand_control::ListSizeDirective;
use crate::query_planner::{
    ast::{
        fragment::FragmentDefinition,
        operation::OperationDefinition,
        selection_item::SelectionItem,
        selection_set::{FieldSelection, SelectionSet},
        value::Value as AstValue,
    },
    planner::plan_nodes::{display_run_if, ConditionGroup, FetchNodePathSegment, FetchRewrite},
    state::supergraph_state::{
        OperationKind, SupergraphDefinition, SupergraphField, SupergraphState, TypeNode,
    },
};
use crate::telemetry::logging::targets;
use ahash::AHashMap;
use sonic_rs::{JsonContainerTrait, JsonValueTrait, Value};
use tracing::warn;

use smallvec::SmallVec;
use std::{collections::BTreeMap, fmt, sync::Arc};

use crate::pipeline::error::{ClientPipelineError, PipelineError};

/// Size overrides threaded from a parent @listSize(sizedFields:[…]) down to children.
/// Each entry is (remaining path from the current selection, size expression).
type SizeOverrides = Vec<(Vec<String>, CostExpr)>;

/// A mathematical cost expression compiled once per query shape.
/// Evaluated with only variable lookups, so no schema traversal at request time.
#[derive(Clone, Debug)]
pub(crate) enum CostExpr {
    /// Compile-time constant.
    Const(u64),
    /// Sum of child expressions.
    Add(Vec<CostExpr>),
    /// The largest child expression, like the costliest type an abstract field can return.
    Max(Vec<CostExpr>),
    /// Product: typically `list_size × per_item_cost`.
    Mul(Box<CostExpr>, Box<CostExpr>),
    /// Conditional on a boolean request variable (@skip / @include).
    Cond {
        variable: String,
        if_true: Box<CostExpr>,
        if_false: Box<CostExpr>,
    },
    /// `expr` when any of the groups holds, 0 otherwise. Like a fetch's `run_if`.
    AnyOf {
        groups: Vec<ConditionGroup>,
        expr: Box<CostExpr>,
    },
    /// Integer resolved from request variables (list size via slicing arguments).
    ListSize {
        field_name: String,
        args: Vec<SlicingArgument>,
        require_one: bool,
        default: usize,
    },
    /// Cost of an input-object argument evaluated from the variable value at request time.
    InputArgCost {
        value: AstValue,
        value_type: TypeNode,
    },
    /// Evaluated for its errors, like a missing slicing argument, it costs nothing. What a list
    /// of size 0 multiplies turns into this, so the checks in it still run.
    Check(Box<CostExpr>),
    /// A selection set compiled once and used in several places, evaluated once per request
    Shared(Arc<CostExpr>),
}

impl CostExpr {
    /// Build an Add, collapsing Const(0) entries and single-element lists.
    fn add_nonzero(exprs: Vec<Self>) -> Self {
        let mut final_exprs = Vec::with_capacity(exprs.len());
        let mut const_total = 0u64;
        for expr in exprs {
            match expr {
                Self::Const(val) => {
                    const_total = const_total.saturating_add(val);
                }
                _ => {
                    final_exprs.push(expr);
                }
            }
        }
        if const_total > 0 {
            final_exprs.push(Self::Const(const_total));
        }
        match final_exprs.len() {
            0 => Self::Const(0),
            1 => final_exprs.into_iter().next().unwrap(),
            _ => Self::Add(final_exprs),
        }
    }

    /// Build a Max, folding constants into one and dropping it when it's 0.
    fn max(exprs: Vec<Self>) -> Self {
        let mut max_const = 0u64;
        let mut final_exprs = Vec::with_capacity(exprs.len());
        for expr in exprs {
            match expr {
                Self::Const(val) => max_const = max_const.max(val),
                _ => final_exprs.push(expr),
            }
        }
        if final_exprs.is_empty() {
            return Self::Const(max_const);
        }
        if max_const > 0 {
            final_exprs.push(Self::Const(max_const));
        }
        if final_exprs.len() == 1 {
            return final_exprs.pop().unwrap();
        }
        Self::Max(final_exprs)
    }

    /// Build a Mul with constant-folding.
    fn mul(lhs: Self, rhs: Self) -> Self {
        match (lhs, rhs) {
            (Self::Const(0), Self::Const(_)) | (Self::Const(_), Self::Const(0)) => Self::Const(0),
            (Self::Const(0), other) | (other, Self::Const(0)) => Self::Check(Box::new(other)),
            (Self::Const(1), other) | (other, Self::Const(1)) => other,
            (Self::Const(a), Self::Const(b)) => Self::Const(a.saturating_mul(b)),
            (lhs, rhs) => Self::Mul(Box::new(lhs), Box::new(rhs)),
        }
    }
}

impl fmt::Display for CostExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Const(n) => write!(f, "{n}"),
            Self::Add(exprs) => {
                write!(f, "(")?;
                for (i, e) in exprs.iter().enumerate() {
                    if i > 0 {
                        write!(f, " + ")?;
                    }
                    write!(f, "{e}")?;
                }
                write!(f, ")")
            }
            Self::Max(exprs) => {
                write!(f, "max(")?;
                for (i, e) in exprs.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{e}")?;
                }
                write!(f, ")")
            }
            Self::Mul(lhs, rhs) => write!(f, "({lhs} * {rhs})"),
            Self::Cond {
                variable,
                if_true,
                if_false,
            } => {
                write!(f, "(if ${variable} then {if_true} else {if_false})")
            }
            Self::AnyOf { groups, expr } => {
                write!(f, "(if {} then {expr} else 0)", display_run_if(groups))
            }
            Self::ListSize {
                field_name: _,
                args,
                require_one,
                default,
            } => {
                let parts: Vec<String> = args
                    .iter()
                    .map(|SlicingArgument { value: v, path, .. }| match v {
                        AstValue::Variable(name) if path.is_empty() => format!("${name}"),
                        AstValue::Variable(name) => format!("${name}.{}", path.join(".")),
                        AstValue::Int(n) => n.to_string(),
                        _ => "?".to_string(),
                    })
                    .collect();
                if parts.len() == 1 {
                    write!(f, "{}", parts[0])
                } else if *require_one {
                    write!(f, "exactlyOne([{}], default={default})", parts.join(", "))
                } else {
                    write!(f, "max([{}], default={default})", parts.join(", "))
                }
            }
            Self::InputArgCost { value, .. } => match value {
                AstValue::Variable(v) => write!(f, "inputCost(${v})"),
                AstValue::Object(_) => write!(f, "inputCost({{...}})"),
                _ => write!(f, "inputCost(...)"),
            },
            Self::Check(expr) => write!(f, "check({expr})"),
            Self::Shared(expr) => write!(f, "{expr}"),
        }
    }
}

pub struct DemandControlFormulaPlan {
    pub(crate) root: FormulaPlanNode,
    pub(crate) actual_cost_plan: Arc<CompiledActualCostPlan>,
    /// `default_costs.input_object`, for `CostExpr::InputArgCost`
    pub(crate) input_object_cost: u64,
}

pub(crate) enum FormulaPlanNode {
    Fetch(FormulaFetchNode),
    Aggregate(Vec<FormulaPlanNode>),
}

pub(crate) struct FormulaFetchNode {
    pub(crate) service_name: String,
    pub(crate) estimated_expr: CostExpr,
}

#[doc(hidden)]
pub fn evaluate_formula_plan(
    formula_plan: &DemandControlFormulaPlan,
    supergraph_state: &SupergraphState,
    variable_payload: &CoerceVariablesPayload,
) -> Result<DemandControlEvaluation, PipelineError> {
    let mut per_subgraph = BTreeMap::new();
    let mut estimation = 0;

    evaluate_formula_plan_node(
        &formula_plan.root,
        supergraph_state,
        variable_payload,
        formula_plan.input_object_cost,
        &mut per_subgraph,
        &mut estimation,
    )?;

    Ok(DemandControlEvaluation {
        estimated_cost: estimation,
        per_subgraph: Arc::new(per_subgraph),
    })
}

fn evaluate_formula_plan_node(
    node: &FormulaPlanNode,
    supergraph_state: &SupergraphState,
    variable_payload: &CoerceVariablesPayload,
    input_object_cost: u64,
    per_subgraph: &mut BTreeMap<String, u64>,
    estimated_cost: &mut u64,
) -> Result<(), PipelineError> {
    match node {
        FormulaPlanNode::Fetch(fetch_node) => {
            let cost = eval_cost_expr(
                &fetch_node.estimated_expr,
                supergraph_state,
                variable_payload,
                input_object_cost,
            )?;
            *estimated_cost = estimated_cost.saturating_add(cost);
            if let Some(subgraph_cost) = per_subgraph.get_mut(&fetch_node.service_name) {
                *subgraph_cost = subgraph_cost.saturating_add(cost);
            } else {
                per_subgraph.insert(fetch_node.service_name.clone(), cost);
            }
        }
        FormulaPlanNode::Aggregate(nodes) => {
            for child in nodes {
                evaluate_formula_plan_node(
                    child,
                    supergraph_state,
                    variable_payload,
                    input_object_cost,
                    per_subgraph,
                    estimated_cost,
                )?;
            }
        }
    }

    Ok(())
}

fn eval_cost_expr(
    expr: &CostExpr,
    supergraph_state: &SupergraphState,
    variable_payload: &CoerceVariablesPayload,
    input_object_cost: u64,
) -> Result<u64, PipelineError> {
    Evaluator {
        supergraph_state,
        variable_payload,
        input_object_cost,
        shared: None,
    }
    .eval(expr)
}

/// Evaluates a `CostExpr`, each `CostExpr::Shared` once
struct Evaluator<'a> {
    supergraph_state: &'a SupergraphState,
    variable_payload: &'a CoerceVariablesPayload,
    input_object_cost: u64,
    /// The cost of each `CostExpr::Shared` evaluated so far, made on the first one, most
    /// expressions have none
    shared: Option<AHashMap<*const CostExpr, u64>>,
}

impl Evaluator<'_> {
    fn eval(&mut self, expr: &CostExpr) -> Result<u64, PipelineError> {
        match expr {
            CostExpr::Const(n) => Ok(*n),
            CostExpr::Add(exprs) => {
                let mut total = 0u64;
                for e in exprs {
                    total = total.saturating_add(self.eval(e)?);
                }
                Ok(total)
            }
            CostExpr::Max(exprs) => {
                let mut max = 0u64;
                for e in exprs {
                    max = max.max(self.eval(e)?);
                }
                Ok(max)
            }
            CostExpr::Mul(lhs, rhs) => {
                let lhs = self.eval(lhs)?;
                let rhs = self.eval(rhs)?;
                Ok(lhs.saturating_mul(rhs))
            }
            CostExpr::Cond {
                variable,
                if_true,
                if_false,
            } => {
                if self.variable_payload.variable_equals_true(variable) {
                    self.eval(if_true)
                } else {
                    self.eval(if_false)
                }
            }
            CostExpr::AnyOf { groups, expr } => {
                let is_true = |name: &str| self.variable_payload.variable_equals_true(name);
                if groups.iter().any(|group| group.holds(is_true)) {
                    self.eval(expr)
                } else {
                    Ok(0)
                }
            }
            CostExpr::ListSize {
                field_name,
                args,
                require_one,
                default,
            } => {
                if *require_one {
                    let mut resolved_count = 0usize;
                    let mut only_value = 0u64;
                    for arg in args {
                        if let Some(resolved) = arg.resolve(self.variable_payload) {
                            resolved_count += 1;
                            only_value = resolved;
                        }
                    }

                    if resolved_count == 1 {
                        Ok(only_value)
                    } else {
                        warn!(
                            target: targets::DEMAND_CONTROL,
                            field = field_name.as_str(),
                            found = resolved_count,
                            "rejecting operation: expected exactly one slicing argument for @listSize"
                        );

                        Err(ClientPipelineError::CostInvalidSlicingArguments {
                            field_name: field_name.clone(),
                            found: resolved_count,
                        }
                        .into())
                    }
                } else {
                    let mut max_value: Option<u64> = None;
                    for arg in args {
                        if let Some(resolved) = arg.resolve(self.variable_payload) {
                            max_value = Some(match max_value {
                                Some(current_max) => current_max.max(resolved),
                                None => resolved,
                            });
                        }
                    }

                    Ok(max_value.unwrap_or(*default as u64))
                }
            }
            CostExpr::Check(expr) => self.eval(expr).map(|_| 0),
            CostExpr::Shared(expr) => {
                let key = Arc::as_ptr(expr);
                if let Some(cost) = self.shared.as_ref().and_then(|shared| shared.get(&key)) {
                    return Ok(*cost);
                }
                let cost = self.eval(expr)?;
                self.shared.get_or_insert_default().insert(key, cost);
                Ok(cost)
            }
            CostExpr::InputArgCost { value, value_type } => Ok(estimate_input_value_cost(
                value,
                value_type,
                self.supergraph_state,
                &self.variable_payload.variables_map,
                self.input_object_cost,
            )),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compile_cost_expr_for_operation(
    operation: &OperationDefinition,
    operation_fragments: &[FragmentDefinition],
    root_type_name: &str,
    operation_kind: Option<&OperationKind>,
    supergraph_state: &SupergraphState,
    default_list_size: usize,
    default_costs: &DemandControlDefaultCosts,
    abstract_types: DemandControlAbstractTypes,
    entity_count: Option<&CostExpr>,
) -> CostExpr {
    let mut compiler = CostCompiler {
        fragments: operation_fragments,
        supergraph: supergraph_state,
        default_costs,
        default_list_size,
        abstract_types,
        entity_count,
        compiled: AHashMap::default(),
        grouped: false,
    };
    let fields_expr = compiler.selection_set(
        &[Scoped::new(&operation.selection_set)],
        root_type_name,
        &Vec::new(),
    );
    let base = match operation_kind {
        Some(OperationKind::Mutation) => default_costs.mutation,
        _ => 0,
    };
    CostExpr::add_nonzero(vec![CostExpr::Const(base), fields_expr])
}

struct CostCompiler<'a> {
    fragments: &'a [FragmentDefinition],
    supergraph: &'a SupergraphState,
    default_costs: &'a DemandControlDefaultCosts,
    default_list_size: usize,
    abstract_types: DemandControlAbstractTypes,
    /// How many entities the `_entities` of an entity fetch asks for, when the plan has a
    /// count for it, see `compile_entity_count`
    entity_count: Option<&'a CostExpr>,
    /// Selection sets compiled under `max`, by what they're compiled from, see `SetKey`
    compiled: AHashMap<SetKey<'a>, CostExpr>,
    /// Compiling the fields of an abstract type's groups, which can share sub-selections, the
    /// same field in two groups would compile its sub-selections twice at every level. Nothing
    /// else compiles a selection set twice, so only then is it looked up.
    grouped: bool,
}

/// What a selection set compiles from: the type it's selected on, and the selection sets merged
/// into it with their conditions
type SetKey<'a> = (
    &'a str,
    SmallVec<[(*const SelectionSet, Conditions<'a>); 1]>,
);

impl<'a> CostCompiler<'a> {
    /// The cost of an object's fields. The fragments of an abstract type can give each of its
    /// types other fields, and an object is of one type, so it costs as much as the costliest.
    fn selection_set(
        &mut self,
        selections: &[Scoped<'a>],
        parent_type: &'a str,
        overrides: &SizeOverrides,
    ) -> CostExpr {
        if self.abstract_types == DemandControlAbstractTypes::Sum {
            // `sum` merges nothing, so nothing is inherited
            let mut exprs = Vec::new();
            for selection_set in selections {
                self.sum_items(selection_set.set, parent_type, overrides, &mut exprs);
            }
            return CostExpr::add_nonzero(exprs);
        }
        // a size from a parent's `sizedFields` makes it compile to something else
        if !self.grouped || !overrides.is_empty() {
            return self.merged_selection_set(selections, parent_type, overrides);
        }
        let key: SetKey<'a> = (
            parent_type,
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
        if let Some(expr) = self.compiled.get(&key) {
            return expr.clone();
        }
        let expr = match self.merged_selection_set(selections, parent_type, overrides) {
            expr @ CostExpr::Const(_) => expr,
            expr => CostExpr::Shared(Arc::new(expr)),
        };
        self.compiled.insert(key, expr.clone());
        expr
    }

    /// `selection_set` under `max`
    fn merged_selection_set(
        &mut self,
        selections: &[Scoped<'a>],
        parent_type: &'a str,
        overrides: &SizeOverrides,
    ) -> CostExpr {
        match fast_shape(selections, parent_type, self.fragments, self.supergraph) {
            Some(FastShape::Plain(plain)) => return self.plain_fields(plain, overrides),
            Some(FastShape::PerType { shared, fragments }) => {
                let per_type = fragments
                    .iter()
                    .map(|(_, fragment)| self.plain_fields(*fragment, overrides))
                    .collect();
                return CostExpr::add_nonzero(vec![
                    self.plain_fields(shared, overrides),
                    CostExpr::max(per_type),
                ]);
            }
            None => {}
        }
        let SelectionGroups {
            shared,
            groups,
            fallback,
        } = group_selections(selections, parent_type, self.fragments, self.supergraph);
        // an object of a type no fragment names gets only the fields on the parent type, so it
        // can be the costliest one too
        let fallback = fallback.filter(|_| {
            self.supergraph
                .all_possible_types(parent_type)
                .is_none_or(|types| {
                    types.iter().any(|type_name| {
                        matches!(
                            self.supergraph.definitions.get(type_name),
                            Some(SupergraphDefinition::Object(_))
                        ) && !groups
                            .iter()
                            .any(|group| group.types.contains(&type_name.as_str()))
                    })
                })
        });
        let grouped = std::mem::replace(&mut self.grouped, true);
        let per_group = CostExpr::max(
            groups
                .iter()
                .map(|group| group.fields.as_slice())
                .chain(fallback.as_deref())
                .map(|fields| self.fields(fields, overrides))
                .collect(),
        );
        let shared = self.fields(&shared, overrides);
        self.grouped = grouped;
        CostExpr::add_nonzero(vec![shared, per_group])
    }

    /// Every field and every fragment adds up, a field selected twice counts twice
    fn sum_items(
        &mut self,
        selection_set: &'a SelectionSet,
        parent_type: &'a str,
        overrides: &SizeOverrides,
        exprs: &mut Vec<CostExpr>,
    ) {
        for item in &selection_set.items {
            let expr = match item {
                SelectionItem::Field(field) => apply_conditions(
                    field.include_if.as_deref(),
                    field.skip_if.as_deref(),
                    with_plain_field(parent_type, field, |field_ref| {
                        self.field(field_ref, overrides)
                    }),
                ),
                SelectionItem::InlineFragment(fragment) => apply_conditions(
                    fragment.include_if.as_deref(),
                    fragment.skip_if.as_deref(),
                    self.selection_set(
                        &[Scoped::new(&fragment.selections)],
                        &fragment.type_condition,
                        overrides,
                    ),
                ),
                // operations are validated, spreads don't cycle
                SelectionItem::FragmentSpread(name) => {
                    let Some(fragment) = self.fragments.iter().find(|f| f.name == *name) else {
                        continue;
                    };
                    self.selection_set(
                        &[Scoped::new(&fragment.selection_set)],
                        &fragment.type_condition,
                        overrides,
                    )
                }
            };
            if !matches!(expr, CostExpr::Const(0)) {
                exprs.push(expr);
            }
        }
    }

    fn plain_fields(&mut self, plain: PlainSelection<'a>, overrides: &SizeOverrides) -> CostExpr {
        let mut exprs = Vec::new();
        plain.for_each(|field| {
            let expr = with_plain_field(plain.parent_type, field, |field_ref| {
                self.field(field_ref, overrides)
            });
            if !matches!(expr, CostExpr::Const(0)) {
                exprs.push(apply_conditions(
                    field.include_if.as_deref(),
                    field.skip_if.as_deref(),
                    expr,
                ));
            }
        });
        CostExpr::add_nonzero(exprs)
    }

    fn fields(&mut self, fields: &[MergedField<'a>], overrides: &SizeOverrides) -> CostExpr {
        let mut exprs = Vec::with_capacity(fields.len());
        // fields under the same conditions share one check of them
        let mut conditional: Vec<(&[Conditions<'a>], Vec<CostExpr>)> = Vec::new();
        for merged in fields {
            let expr = self.field(merged.as_ref(), overrides);
            if matches!(expr, CostExpr::Const(0)) {
                continue;
            }
            if merged.alternatives.is_empty() {
                exprs.push(expr);
                continue;
            }
            let alternatives = merged.alternatives.as_slice();
            match conditional
                .iter_mut()
                .find(|(existing, _)| *existing == alternatives)
            {
                Some((_, group)) => group.push(expr),
                None => conditional.push((alternatives, vec![expr])),
            }
        }
        for (alternatives, group) in conditional {
            let group = CostExpr::add_nonzero(group);
            let when = |conditions: &Conditions<'a>, expr| {
                conditions.iter().fold(expr, |expr, (include_if, skip_if)| {
                    apply_conditions(*include_if, *skip_if, expr)
                })
            };
            // counted once when one of them holds
            exprs.push(match alternatives {
                [conditions] => when(conditions, group),
                _ => CostExpr::AnyOf {
                    groups: alternatives
                        .iter()
                        .filter_map(|conditions| {
                            let include_if =
                                conditions.iter().filter_map(|(include_if, _)| *include_if);
                            let skip_if = conditions.iter().filter_map(|(_, skip_if)| *skip_if);
                            ConditionGroup::new(
                                include_if.map(str::to_string).collect(),
                                skip_if.map(str::to_string).collect(),
                            )
                        })
                        .collect(),
                    expr: Box::new(group),
                },
            });
        }
        CostExpr::add_nonzero(exprs)
    }

    fn field(&mut self, merged: FieldRef<'_, 'a>, overrides: &SizeOverrides) -> CostExpr {
        let field = merged.field;
        if field.name == "__typename" {
            return CostExpr::Const(0);
        }
        if field.name == "_entities" {
            return self.entities(merged);
        }

        let field_name = field.name.as_str();
        let (override_list_size, mut child_overrides) = split_size_overrides(overrides, field_name);

        let supergraph_state = self.supergraph;
        let parent_type_name = merged.parent_type;
        let field_def = supergraph_state
            .definitions
            .get(parent_type_name)
            .and_then(|def| def.fields().get(field_name));

        let mut base_parts: Vec<CostExpr> = Vec::new();
        let mut own_list_size_expr: Option<CostExpr> = override_list_size;

        let return_type_name = if let Some(def) = field_def {
            let mut base_cost = def.cost.as_ref().map(|c| c.weight).unwrap_or(0);
            if let Some(arguments) = &field.arguments {
                for key in arguments.keys() {
                    if let Some(cost) = def.cost_by_arguments.get(key) {
                        base_cost = base_cost.saturating_add(cost.weight);
                    }
                    if let Some(arg_type) = def.argument_types.get(key) {
                        // Only `input Something` arguments can have `@cost` for their fields.
                        // Scalars, enums and scalar lists always evaluate to 0, so we can skip those.
                        if is_input_object_typed(arg_type, supergraph_state) {
                            if let Some(arg_value) = arguments.get_argument(key) {
                                base_parts.push(CostExpr::InputArgCost {
                                    value: arg_value.clone(),
                                    value_type: arg_type.clone(),
                                });
                            }
                        }
                    }
                }
            }
            if base_cost > 0 {
                base_parts.insert(0, CostExpr::Const(base_cost));
            }
            own_list_size_expr = compile_list_size_for_field(
                def,
                field,
                own_list_size_expr,
                &mut child_overrides,
                &mut base_parts,
                self.default_list_size,
            );
            def.field_type.inner_type()
        } else {
            parent_type_name
        };

        let return_type_cost =
            demand_control_definition_cost(supergraph_state, return_type_name, self.default_costs);
        let children_expr =
            self.selection_set(merged.selections, return_type_name, &child_overrides);

        let push_item_costs = |parts: &mut Vec<CostExpr>| {
            if return_type_cost > 0 {
                parts.push(CostExpr::Const(return_type_cost));
            }
            if !matches!(children_expr, CostExpr::Const(0)) {
                parts.push(children_expr);
            }
        };
        match own_list_size_expr {
            // base + list_size × (type_cost + child_cost)
            Some(list_size) => {
                let mut per_item = Vec::new();
                push_item_costs(&mut per_item);
                let list_cost = CostExpr::mul(list_size, CostExpr::add_nonzero(per_item));
                CostExpr::add_nonzero(vec![CostExpr::add_nonzero(base_parts), list_cost])
            }
            None => {
                push_item_costs(&mut base_parts);
                CostExpr::add_nonzero(base_parts)
            }
        }
    }

    fn entities(&mut self, merged: FieldRef<'_, 'a>) -> CostExpr {
        // The `representations` argument is injected by the query planner at runtime
        // and is not part of the user-provided variables payload, so it cannot be
        // resolved during estimated-cost evaluation. The plan says how many objects
        // the fetch extends, and an entity fetch is costed with that count, see
        // `compile_entity_count`. Without one we approximate it with the configured
        // default `list_size`. We always count at least one entity, otherwise an
        // `_entities` fetch coming from a singleton parent (or a configuration with
        // `list_size: 0`) would be estimated as zero work.
        let entity_count = match self.entity_count {
            Some(entity_count) => entity_count.clone(),
            None => CostExpr::Const(self.default_list_size.max(1) as u64),
        };

        let mut types: Vec<&'a str> = merged
            .selections
            .iter()
            .flat_map(|selection_set| &selection_set.set.items)
            .filter_map(|item| match item {
                SelectionItem::InlineFragment(fragment) => Some(fragment.type_condition.as_str()),
                _ => None,
            })
            .collect();
        types.sort_unstable();
        types.dedup();
        let type_cost = |type_name: &str| {
            demand_control_definition_cost(self.supergraph, type_name, self.default_costs)
        };

        let per_entity =
            if self.abstract_types == DemandControlAbstractTypes::Max && !types.is_empty() {
                // an entity is of one of the types, it costs as much as the costliest one and its
                // fields together
                CostExpr::max(
                    types
                        .iter()
                        .map(|type_name| {
                            CostExpr::add_nonzero(vec![
                                CostExpr::Const(type_cost(type_name)),
                                self.selection_set(merged.selections, type_name, &Vec::new()),
                            ])
                        })
                        .collect(),
                )
            } else {
                CostExpr::add_nonzero(vec![
                    CostExpr::Const(
                        types
                            .iter()
                            .map(|type_name| type_cost(type_name))
                            .max()
                            .unwrap_or(0),
                    ),
                    self.selection_set(merged.selections, merged.parent_type, &Vec::new()),
                ])
            };

        CostExpr::mul(entity_count, per_entity)
    }
}

/// What one fetch of the plan selects, and the response path it writes that under.
pub(crate) struct ResponseSource<'plan> {
    /// Response keys from the root, without `@` and type conditions. Empty for a root fetch.
    pub(crate) path: Vec<&'plan str>,
    pub(crate) selections: &'plan [SelectionItem],
    pub(crate) fragments: &'plan [FragmentDefinition],
    pub(crate) root_type_name: &'plan str,
    /// How the planner's aliases go back to the client's keys, which are the ones in paths.
    pub(crate) output_rewrites: &'plan [FetchRewrite],
    /// Of the subgraph the fetch goes to: a list is sized by the subgraph that returns it.
    pub(crate) default_list_size: usize,
}

impl ResponseSource<'_> {
    /// Whether the field the fetch writes as `written_key`, below the response keys
    /// `keys_above`, is in the response as `key`.
    fn writes_key(&self, keys_above: &[&str], written_key: &str, key: &str) -> bool {
        if written_key == key {
            return true;
        }
        self.output_rewrites.iter().any(|rewrite| {
            let FetchRewrite::KeyRenamer(renamer) = rewrite else {
                return false;
            };
            // a rename's path reads the fields above it by the keys they're renamed to
            renamer.rename_key_to == key
                && renamer
                    .path
                    .iter()
                    .filter_map(|segment| match segment {
                        FetchNodePathSegment::Key(key) => Some(key.as_str()),
                        _ => None,
                    })
                    .eq(keys_above.iter().copied().chain([written_key]))
        })
    }
}

/// How many entities a fetch at `paths` sends: the objects at each path, added up, and at
/// least one. A path no fetch of the plan selects counts `fallback`.
pub(crate) fn compile_entity_count(
    paths: &[Vec<&str>],
    sources: &[ResponseSource<'_>],
    supergraph_state: &SupergraphState,
    fallback: usize,
) -> CostExpr {
    let counts = paths
        .iter()
        .map(|path| {
            compile_object_count(path, sources, supergraph_state)
                .unwrap_or(CostExpr::Const(fallback as u64))
        })
        .collect();
    CostExpr::max(vec![CostExpr::add_nonzero(counts), CostExpr::Const(1)])
}

/// The objects at `path`, the product of the list sizes on it. `None` when no fetch selects
/// it. A fetch that selects part of the way down starts from the objects at its own path, and
/// when fetches size a list differently, they fill the same objects, so the largest count wins.
fn compile_object_count(
    path: &[&str],
    sources: &[ResponseSource<'_>],
    supergraph_state: &SupergraphState,
) -> Option<CostExpr> {
    compile_object_count_at(
        path.len(),
        path,
        sources,
        supergraph_state,
        &mut AHashMap::new(),
    )
}

/// The objects at the first `depth` keys of `path`. `known` keeps each count once it's worked
/// out, `None` when no fetch selects that far.
fn compile_object_count_at(
    depth: usize,
    path: &[&str],
    sources: &[ResponseSource<'_>],
    supergraph_state: &SupergraphState,
    known: &mut AHashMap<usize, Option<CostExpr>>,
) -> Option<CostExpr> {
    if depth == 0 {
        return Some(CostExpr::Const(1));
    }
    if let Some(count) = known.get(&depth) {
        return count.clone();
    }

    let mut candidates = Vec::new();
    for source in sources {
        let above = source.path.len();
        if above >= depth || !path.starts_with(&source.path) {
            continue;
        }
        let Some(list_sizes) = PathWalk::new(source, supergraph_state).compile_list_sizes(
            source.selections,
            source.root_type_name,
            &path[above..depth],
            &Vec::new(),
        ) else {
            continue;
        };
        let Some(objects_above) =
            compile_object_count_at(above, path, sources, supergraph_state, known)
        else {
            continue;
        };
        candidates.push(CostExpr::mul(objects_above, list_sizes));
    }

    let count = (!candidates.is_empty()).then(|| CostExpr::max(candidates));
    known.insert(depth, count.clone());
    count
}

/// A walk down the selections of one fetch, along a response path.
struct PathWalk<'walk, 'plan> {
    source: &'walk ResponseSource<'plan>,
    supergraph_state: &'plan SupergraphState,
    /// The response keys walked into so far.
    keys_above: Vec<&'walk str>,
    visited_fragments: Vec<&'plan str>,
}

impl<'walk, 'plan> PathWalk<'walk, 'plan> {
    fn new(source: &'walk ResponseSource<'plan>, supergraph_state: &'plan SupergraphState) -> Self {
        Self {
            source,
            supergraph_state,
            keys_above: Vec::new(),
            visited_fragments: Vec::new(),
        }
    }

    /// The list sizes of the fields `keys` names, one inside the other, multiplied. `None`
    /// when the selections don't go all the way down. A key selected in fragments on several
    /// types counts with its largest size: a path doesn't say which type its objects have.
    fn compile_list_sizes(
        &mut self,
        selections: &'plan [SelectionItem],
        parent_type_name: &'plan str,
        keys: &[&'walk str],
        inherited_overrides: &SizeOverrides,
    ) -> Option<CostExpr> {
        let (key, keys_below) = keys.split_first()?;
        let mut sizes = Vec::new();

        for item in selections {
            let size = match item {
                // the entities of an entity fetch are the objects at the fetch's own path
                SelectionItem::Field(field) if field.name == "_entities" => self
                    .compile_list_sizes(
                        &field.selections.items,
                        parent_type_name,
                        keys,
                        inherited_overrides,
                    ),
                SelectionItem::Field(field) => {
                    if !self
                        .source
                        .writes_key(&self.keys_above, field.selection_identifier(), key)
                    {
                        continue;
                    }
                    let (self_override, mut child_overrides) =
                        split_size_overrides(inherited_overrides, field.name.as_str());
                    let field_def = self
                        .supergraph_state
                        .definitions
                        .get(parent_type_name)
                        .and_then(|def| def.fields().get(field.name.as_str()));
                    let (list_size, return_type_name) = match field_def {
                        Some(def) => (
                            compile_list_size_for_field(
                                def,
                                field,
                                self_override,
                                &mut child_overrides,
                                // the fetch's own cost checks them
                                &mut Vec::new(),
                                self.source.default_list_size,
                            ),
                            def.field_type.inner_type(),
                        ),
                        None => (self_override, parent_type_name),
                    };
                    let list_size = list_size.unwrap_or(CostExpr::Const(1));
                    let size = if keys_below.is_empty() {
                        Some(list_size)
                    } else {
                        self.keys_above.push(key);
                        let sizes_below = self.compile_list_sizes(
                            &field.selections.items,
                            return_type_name,
                            keys_below,
                            &child_overrides,
                        );
                        self.keys_above.pop();
                        sizes_below.map(|sizes_below| CostExpr::mul(list_size, sizes_below))
                    };
                    // a field that's off puts no objects there, and its size isn't read
                    size.map(|size| {
                        apply_conditions(
                            field.include_if.as_deref(),
                            field.skip_if.as_deref(),
                            size,
                        )
                    })
                }
                SelectionItem::InlineFragment(fragment) => self
                    .compile_list_sizes(
                        &fragment.selections.items,
                        fragment.type_condition.as_str(),
                        keys,
                        inherited_overrides,
                    )
                    .map(|size| {
                        apply_conditions(
                            fragment.include_if.as_deref(),
                            fragment.skip_if.as_deref(),
                            size,
                        )
                    }),
                SelectionItem::FragmentSpread(fragment_name) => {
                    if self.visited_fragments.contains(&fragment_name.as_str()) {
                        continue;
                    }
                    let Some(fragment_def) = self
                        .source
                        .fragments
                        .iter()
                        .find(|fragment| fragment.name == *fragment_name)
                    else {
                        continue;
                    };
                    self.visited_fragments.push(fragment_name.as_str());
                    let size = self.compile_list_sizes(
                        &fragment_def.selection_set.items,
                        fragment_def.type_condition.as_str(),
                        keys,
                        inherited_overrides,
                    );
                    self.visited_fragments.pop();
                    size
                }
            };
            sizes.extend(size);
        }

        (!sizes.is_empty()).then(|| CostExpr::max(sizes))
    }
}

/// The sizes a parent's `@listSize(sizedFields:)` handed down, split into the one for the
/// field itself and the ones for the fields under it.
fn split_size_overrides(
    inherited_overrides: &SizeOverrides,
    field_name: &str,
) -> (Option<CostExpr>, SizeOverrides) {
    let self_override = inherited_overrides
        .iter()
        .find(|(path, _)| path.len() == 1 && path[0] == field_name)
        .map(|(_, expr)| expr.clone());
    let child_inherited = inherited_overrides
        .iter()
        .filter(|(path, _)| path.len() > 1 && path[0] == field_name)
        .map(|(path, expr)| (path[1..].to_vec(), expr.clone()))
        .collect();
    (self_override, child_inherited)
}

/// The size a field multiplies its contents by, `None` when it isn't a list: the size a
/// parent's `sizedFields` gave it, then its own `@listSize`, then the default list size.
/// A `@listSize(sizedFields:)` on the field sizes the fields under it instead, those go
/// to `child_overrides`. Slicing arguments that have to be checked though they don't size
/// the field go to `checks`.
fn compile_list_size_for_field(
    def: &SupergraphField,
    field: &FieldSelection,
    override_list_size: Option<CostExpr>,
    child_overrides: &mut SizeOverrides,
    checks: &mut Vec<CostExpr>,
    default_list_size: usize,
) -> Option<CostExpr> {
    let mut own_list_size_expr = override_list_size;
    if let Some(list_size_directive) = &def.list_size {
        let size_expr =
            compile_cost_expr_for_list_size(list_size_directive, field, default_list_size);
        // the slicing arguments are checked even when the size isn't the list's own, a
        // `sizedFields` one or a parent's sets it
        let require_one = matches!(
            size_expr,
            CostExpr::ListSize {
                require_one: true,
                ..
            }
        );
        if let Some(sized_fields) = &list_size_directive.sized_fields {
            for path in sized_fields {
                child_overrides.push((path.clone(), size_expr.clone()));
            }
            if require_one {
                checks.push(CostExpr::Check(Box::new(size_expr)));
            }
        } else if def.field_type.is_list() && own_list_size_expr.is_none() {
            own_list_size_expr = Some(size_expr);
        } else if require_one {
            checks.push(CostExpr::Check(Box::new(size_expr)));
        }
    }
    if own_list_size_expr.is_none() && def.field_type.is_list() {
        own_list_size_expr = Some(CostExpr::Const(default_list_size as u64));
    }
    own_list_size_expr
}

fn apply_conditions(
    include_if: Option<&str>,
    skip_if: Option<&str>,
    mut expr: CostExpr,
) -> CostExpr {
    if let Some(include_if) = include_if {
        expr = CostExpr::Cond {
            variable: include_if.to_string(),
            if_true: Box::new(expr),
            if_false: Box::new(CostExpr::Const(0)),
        };
    }
    if let Some(skip_if) = skip_if {
        expr = CostExpr::Cond {
            variable: skip_if.to_string(),
            if_true: Box::new(CostExpr::Const(0)),
            if_false: Box::new(expr),
        };
    }
    expr
}

fn compile_cost_expr_for_list_size(
    directive: &ListSizeDirective,
    field: &FieldSelection,
    default_list_size: usize,
) -> CostExpr {
    // A slicing argument the request gives wins, `assumedSize` is for when it gives none
    let fallback_size = directive.assumed_size.unwrap_or(default_list_size);
    let Some(slicing_arguments) = &directive.slicing_arguments else {
        return CostExpr::Const(fallback_size as u64);
    };
    let mut args = Vec::new();
    for (index, segments) in slicing_arguments.iter().enumerate() {
        let schema = directive.slicing_paths.get(index);
        let defaults = schema.map_or(&[][..], |schema| schema.defaults.as_slice());
        let given = field
            .arguments
            .as_ref()
            .and_then(|arguments| arguments.get_argument(&segments[0]));
        let Some(value) = given.or(defaults.first().and_then(Option::as_ref)) else {
            continue;
        };
        args.push(SlicingArgument {
            value: value.clone(),
            path: segments[1..].to_vec(),
            defaults: defaults
                .iter()
                .any(Option::is_some)
                .then(|| defaults.into()),
            is_list: schema.is_some_and(|schema| schema.is_list),
        });
    }
    // When `requireOneSlicingArgument` is set we must always evaluate at request
    // time so that the "exactly one slicing argument" rule can be enforced (0 or
    // 2+ resolved arguments → error), even when none of the slicing arguments are
    // present on the field. Without it, an empty `args` list can safely fall back
    // to the default list size.
    if !directive.require_one_slicing_argument && args.is_empty() {
        return CostExpr::Const(fallback_size as u64);
    }
    CostExpr::ListSize {
        field_name: field.name.clone(),
        args,
        require_one: directive.require_one_slicing_argument,
        default: fallback_size,
    }
}

pub(crate) fn estimate_input_value_cost(
    value: &AstValue,
    value_type: &TypeNode,
    supergraph_state: &SupergraphState,
    variables_map: &Option<VariablesMap>,
    input_object_cost: u64,
) -> u64 {
    match value {
        AstValue::Variable(var_name) => variables_map
            .as_ref()
            .and_then(|variables| variables.get(var_name))
            .map(|json_value| {
                estimate_input_json_value_cost(
                    json_value,
                    value_type,
                    supergraph_state,
                    input_object_cost,
                )
            })
            .unwrap_or(0),
        AstValue::Object(object) => estimate_input_object_cost(
            object.iter().map(|(key, value)| (key.as_str(), value)),
            value_type,
            supergraph_state,
            input_object_cost,
            |nested_value, nested_type| {
                estimate_input_value_cost(
                    nested_value,
                    nested_type,
                    supergraph_state,
                    variables_map,
                    input_object_cost,
                )
            },
        ),
        AstValue::List(values) => match value_type.unwrap_non_null() {
            TypeNode::List(inner_type) => values
                .iter()
                .map(|item| {
                    estimate_input_value_cost(
                        item,
                        inner_type,
                        supergraph_state,
                        variables_map,
                        input_object_cost,
                    )
                })
                .fold(0, u64::saturating_add),
            _ => 0,
        },
        AstValue::Null => 0,
        _ => 0,
    }
}

fn estimate_input_json_value_cost(
    value: &Value,
    value_type: &TypeNode,
    supergraph_state: &SupergraphState,
    input_object_cost: u64,
) -> u64 {
    if value.is_null() {
        return 0;
    }

    if let Some(array) = value.as_array() {
        return match value_type.unwrap_non_null() {
            TypeNode::List(inner_type) => array
                .iter()
                .map(|item| {
                    estimate_input_json_value_cost(
                        item,
                        inner_type,
                        supergraph_state,
                        input_object_cost,
                    )
                })
                .fold(0, u64::saturating_add),
            _ => 0,
        };
    }

    if let Some(object) = value.as_object() {
        return estimate_input_object_cost(
            object.iter(),
            value_type,
            supergraph_state,
            input_object_cost,
            |nested_value, nested_type| {
                estimate_input_json_value_cost(
                    nested_value,
                    nested_type,
                    supergraph_state,
                    input_object_cost,
                )
            },
        );
    }

    0
}

fn estimate_input_object_cost<'a, V, I, F>(
    fields: I,
    value_type: &TypeNode,
    supergraph_state: &SupergraphState,
    input_object_cost: u64,
    nested_cost: F,
) -> u64
where
    V: 'a,
    I: Iterator<Item = (&'a str, &'a V)>,
    F: Fn(&V, &TypeNode) -> u64,
{
    let TypeNode::Named(type_name) = value_type.unwrap_non_null() else {
        return 0;
    };

    let Some(SupergraphDefinition::InputObject(input_object)) =
        supergraph_state.definitions.get(type_name)
    else {
        return 0;
    };

    fields
        .filter_map(|(field_name, field_value)| {
            let input_field = input_object.fields.get(field_name)?;
            let field_cost = input_field
                .cost
                .as_ref()
                .map(|cost| cost.weight)
                .unwrap_or(0);
            Some(field_cost.saturating_add(nested_cost(field_value, &input_field.field_type)))
        })
        .fold(0, u64::saturating_add)
        // Every input object instance contributes a default cost (1 unless
        // configured) in addition to any per-field `@cost(weight)` contributions,
        // so an input object without `@cost` directives still consumes budget
        // proportional to the depth/breadth of the values being passed in.
        .saturating_add(input_object_cost)
}

pub(crate) fn is_input_object_typed(
    value_type: &TypeNode,
    supergraph_state: &SupergraphState,
) -> bool {
    match value_type {
        TypeNode::NonNull(inner) | TypeNode::List(inner) => {
            is_input_object_typed(inner, supergraph_state)
        }
        TypeNode::Named(name) => matches!(
            supergraph_state.definitions.get(name),
            Some(SupergraphDefinition::InputObject(_))
        ),
    }
}

/// A slicing argument of a `@listSize` field, as the request gives it
#[derive(Clone, Debug)]
pub(crate) struct SlicingArgument {
    value: AstValue,
    /// Where the size is within `value`, for a nested slicing argument
    path: Vec<String>,
    /// The schema defaults of the argument and of each step of `path`, for what the request
    /// leaves out. Boxed, they're rare and would make every argument bigger.
    defaults: Option<Box<[Option<AstValue>]>>,
    /// Its last step is a list, the size is how many items it has
    is_list: bool,
}

impl SlicingArgument {
    /// Its size. What the request leaves out gets its default, what it sends as `null` stays
    /// `null`.
    fn resolve(&self, variable_payload: &CoerceVariablesPayload) -> Option<u64> {
        let (default, defaults) = split_defaults(self.defaults.as_deref().unwrap_or_default());
        self.ast(&self.value, default, &self.path, defaults, variable_payload)
    }

    /// The size at `path` within `value`, or within `default` when `value` is a variable the
    /// request doesn't send. `defaults` are those of the steps of `path`.
    fn ast(
        &self,
        value: &AstValue,
        default: Option<&AstValue>,
        path: &[String],
        defaults: &[Option<AstValue>],
        variable_payload: &CoerceVariablesPayload,
    ) -> Option<u64> {
        if let AstValue::Variable(name) = value {
            let sent = variable_payload
                .variables_map
                .as_ref()
                .and_then(|variables| variables.get(name));
            return match sent {
                Some(sent) => self.json(sent, path, defaults, variable_payload),
                None => self.ast(default?, None, path, defaults, variable_payload),
            };
        }
        let Some((step, path)) = path.split_first() else {
            return match value {
                AstValue::Null => None,
                AstValue::List(items) => Some(items.len() as u64),
                // one item where a list is expected is a list of one
                _ if self.is_list => Some(1),
                AstValue::Int(size) => Some((*size).max(0) as u64),
                _ => None,
            };
        };
        let AstValue::Object(object) = value else {
            return None;
        };
        let (step_default, defaults) = split_defaults(defaults);
        match object.get(step) {
            Some(nested) => self.ast(nested, step_default, path, defaults, variable_payload),
            None => self.ast(step_default?, None, path, defaults, variable_payload),
        }
    }

    fn json(
        &self,
        value: &Value,
        path: &[String],
        defaults: &[Option<AstValue>],
        variable_payload: &CoerceVariablesPayload,
    ) -> Option<u64> {
        let Some((step, path)) = path.split_first() else {
            if value.is_null() {
                return None;
            }
            if let Some(items) = value.as_array() {
                return Some(items.len() as u64);
            }
            if self.is_list {
                return Some(1);
            }
            return value
                .as_u64()
                .or_else(|| value.as_i64().map(|size| size.max(0) as u64));
        };
        let object = value.as_object()?;
        let (step_default, defaults) = split_defaults(defaults);
        match object.get(step) {
            Some(nested) => self.json(nested, path, defaults, variable_payload),
            None => self.ast(step_default?, None, path, defaults, variable_payload),
        }
    }
}

/// The default of the first step, and those of the rest
fn split_defaults(defaults: &[Option<AstValue>]) -> (Option<&AstValue>, &[Option<AstValue>]) {
    match defaults {
        [default, rest @ ..] => (default.as_ref(), rest),
        [] => (None, &[]),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{evaluate_formula_plan, CoerceVariablesPayload};
    use crate::config::demand_control::DemandControlConfig;
    use crate::pipeline::demand_control::runtime::DemandControlRuntime;
    use crate::query_planner::{
        ast::normalization::normalize_operation,
        state::supergraph_state::SupergraphState,
        tests::testkit::{build_query_plan_with_defaults, read_supergraph},
        utils::parsing::{parse_operation, parse_schema},
    };
    use crate::telemetry::metrics::Metrics;

    const FIXTURE: &str = "fixture/tests/demand-control-abstract.supergraph.graphql";

    /// The estimated cost of `query`, with `default_costs` as a JSON object and a default list
    /// size of 10
    fn estimate(query: &str, variables: &str, default_costs: &str) -> u64 {
        estimate_with(query, variables, default_costs, "sum")
    }

    /// `estimate` with `abstract_types: max`
    fn estimate_max(query: &str, variables: &str, default_costs: &str) -> u64 {
        estimate_with(query, variables, default_costs, "max")
    }

    fn estimate_with(
        query: &str,
        variables: &str,
        default_costs: &str,
        abstract_types: &str,
    ) -> u64 {
        try_estimate(query, variables, default_costs, abstract_types).unwrap()
    }

    fn try_estimate(
        query: &str,
        variables: &str,
        default_costs: &str,
        abstract_types: &str,
    ) -> Result<u64, String> {
        let config: DemandControlConfig = sonic_rs::from_str(&format!(
            r#"{{
                "enabled": true,
                "operation_cost": {{ "max": 0, "mode": "measure" }},
                "subgraphs_budget": {{ "mode": "measure" }},
                "default_list_size": {{ "all": 10 }},
                "default_costs": {default_costs},
                "abstract_types": "{abstract_types}"
            }}"#
        ))
        .unwrap();
        let runtime =
            DemandControlRuntime::from_config(Some(&config), Arc::new(Metrics::new(None))).unwrap();
        let supergraph = SupergraphState::new(&parse_schema(&read_supergraph(FIXTURE)));
        let operation = normalize_operation(&supergraph, &parse_operation(query), None)
            .unwrap()
            .operation;
        let query_plan = build_query_plan_with_defaults(FIXTURE, parse_operation(query)).unwrap();
        let root_type = if query.trim_start().starts_with("mutation") {
            "Mutation"
        } else {
            "Query"
        };
        let formula_plan = runtime.compile_plan(&query_plan, &operation, root_type, &supergraph);
        let variables = CoerceVariablesPayload {
            variables_map: Some(sonic_rs::from_str(variables).unwrap()),
        };
        evaluate_formula_plan(&formula_plan, &supergraph, &variables)
            .map(|evaluation| evaluation.estimated_cost)
            .map_err(|error| error.to_string())
    }

    /// Scalars and enums cost 1, mutations and input objects nothing
    const LIKE_A_SCALAR_COUNTER: &str =
        r#"{ "mutation": 0, "scalar": 1, "enum": 1, "input_object": 0 }"#;

    #[test]
    fn union_fragments_cost_as_the_costliest_member() {
        let query = "{
          messages {
            payload {
              ... on StoreCreated { nameAllLocales { locale value } }
              ... on StoreNameSet { nameAllLocales { locale value } }
            }
          }
        }";
        // 20 messages × (message 1 + payload 1 + max(1 + 1 + 1, 1 + 1 + 1))
        assert_eq!(estimate_max(query, "{}", LIKE_A_SCALAR_COUNTER), 100);
        // `sum` adds both
        assert_eq!(
            estimate(query, "{}", LIKE_A_SCALAR_COUNTER),
            20 * (1 + 1 + 3 + 3)
        );
        // a member with fewer fields doesn't add to it either
        let query = "{
          messages {
            payload {
              ... on StoreCreated { nameAllLocales { locale value } }
              ... on StoreDeleted { id }
            }
          }
        }";
        assert_eq!(estimate_max(query, "{}", LIKE_A_SCALAR_COUNTER), 100);
        assert_eq!(estimate_max(query, "{}", "{}"), 20 * (1 + 1 + 1));
        assert_eq!(
            estimate(query, "{}", LIKE_A_SCALAR_COUNTER),
            20 * (1 + 1 + 3 + 1)
        );
    }

    #[test]
    fn a_field_selected_on_the_interface_and_a_fragment_counts_once() {
        let query = "{
          channels {
            id
            key
            geoLocation {
              type
              ... on Point { __typename coordinates type }
            }
          }
        }";
        // 20 channels × (channel 1 + id 1 + key 1 + geoLocation 1 + type 1 + coordinates 1)
        assert_eq!(estimate_max(query, "{}", LIKE_A_SCALAR_COUNTER), 120);
        // `sum` counts `type` twice
        assert_eq!(estimate(query, "{}", LIKE_A_SCALAR_COUNTER), 140);
    }

    #[test]
    fn a_repeated_field_counts_once_whatever_its_conditions() {
        let estimate =
            |query: &str, variables: &str| estimate_max(query, variables, LIKE_A_SCALAR_COUNTER);
        // 20 × (channel 1 + key 1), the response has one `key` either way
        let query = "query($v: Boolean!) { channels { key key @include(if: $v) } }";
        assert_eq!(estimate(query, r#"{"v": true}"#), 40);
        assert_eq!(estimate(query, r#"{"v": false}"#), 40);

        // counted when one of its conditions holds, 20 × (channel 1 + id 1 + key 1)
        let query = "query($a: Boolean!, $b: Boolean!) {
          channels { id key @include(if: $a) key @include(if: $b) }
        }";
        assert_eq!(estimate(query, r#"{"a": true, "b": false}"#), 60);
        assert_eq!(estimate(query, r#"{"a": false, "b": true}"#), 60);
        assert_eq!(estimate(query, r#"{"a": false, "b": false}"#), 40);

        // the fields of a conditional selection count only when it's on
        let query = "query($x: Boolean!) { channels @include(if: $x) { id } channels { key } }";
        assert_eq!(estimate(query, r#"{"x": true}"#), 60);
        assert_eq!(estimate(query, r#"{"x": false}"#), 40);

        // a `Point` gets `type` either way, 20 × (channel 1 + geoLocation 1 + type 1 + coordinates 1)
        let query = "query($t: Boolean!) {
          channels { geoLocation { type @include(if: $t) ... on Point { coordinates type } } }
        }";
        assert_eq!(estimate(query, r#"{"t": true}"#), 80);
        assert_eq!(estimate(query, r#"{"t": false}"#), 80);
    }

    #[test]
    fn a_repeated_field_costs_as_its_object_type_defines() {
        // a `Point`'s `bbox` costs 5, whichever selection of it comes first,
        // 20 × (channel 1 + geoLocation 1 + bbox 5)
        for query in [
            "{ channels { geoLocation { bbox ... on Point { bbox } } } }",
            "{ channels { geoLocation { ... on Point { bbox } bbox } } }",
        ] {
            assert_eq!(estimate_max(query, "{}", "{}"), 140, "{query}");
        }
    }

    #[test]
    fn a_slicing_argument_wins_over_assumed_size() {
        let query = "query($n: Int) { items(first: $n) { id } }";
        assert_eq!(estimate(query, r#"{"n": 3}"#, "{}"), 3);
        // none given, `assumedSize` it is, not the default list size
        assert_eq!(estimate(query, "{}", "{}"), 7);
        assert_eq!(estimate("{ items { id } }", "{}", "{}"), 7);
        // the largest of the given ones
        assert_eq!(
            estimate("{ items(first: 2, last: 5) { id } }", "{}", "{}"),
            5
        );
    }

    #[test]
    fn a_left_out_slicing_argument_gets_its_default() {
        // `first: Int = 10`, each item costs 1
        for field in ["pagedItems", "optionalPagedItems"] {
            let query = format!("query($n: Int) {{ {field}(first: $n) {{ id }} }}");
            assert_eq!(estimate(&format!("{{ {field} {{ id }} }}"), "{}", "{}"), 10);
            assert_eq!(estimate(&query, "{}", "{}"), 10, "{field}, $n not sent");
            assert_eq!(estimate(&query, r#"{"n": 3}"#, "{}"), 3);
        }
        // sent as `null`, it's `null`: none given, `assumedSize` it is
        let query = "query($n: Int) { optionalPagedItems(first: $n) { id } }";
        assert_eq!(estimate(query, r#"{"n": null}"#, "{}"), 7);
    }

    #[test]
    fn default_costs_are_configurable() {
        // built-in scalars count too, `__typename` never does
        assert_eq!(
            estimate("{ name status __typename }", "{}", LIKE_A_SCALAR_COUNTER),
            2
        );
        assert_eq!(estimate("{ name status __typename }", "{}", "{}"), 0);
        // an input object costs 1 by default
        let query = r#"{ find(filter: { name: "a" }) { id } }"#;
        assert_eq!(estimate(query, "{}", "{}"), 2);
        assert_eq!(estimate(query, "{}", r#"{ "input_object": 0 }"#), 1);
        // a mutation costs 10 by default
        let query = "mutation { createItem(name: \"a\") { id } }";
        assert_eq!(estimate(query, "{}", "{}"), 11);
        assert_eq!(estimate(query, "{}", r#"{ "mutation": 0 }"#), 1);
    }

    #[test]
    fn required_slicing_arguments_are_checked_even_when_the_items_are_free() {
        // `String` costs 0 by default, so the list costs nothing, the check still runs
        for query in ["{ names }", "{ names(first: 2, last: 3) }"] {
            assert!(try_estimate(query, "{}", "{}", "sum").is_err(), "{query}");
        }
        assert_eq!(estimate("{ names(first: 2) }", "{}", "{}"), 0);
        // and when the field is skipped, it isn't
        let query = "query($s: Boolean!) { names @skip(if: $s) }";
        assert_eq!(estimate(query, r#"{"s": true}"#, "{}"), 0);
    }

    #[test]
    fn a_nested_slicing_argument_gets_its_input_field_default() {
        // `Page.first` defaults to 100, each item costs 1
        let query = "query($page: Page) { itemsByPage(page: $page) { id } }";
        let free_input = r#"{ "input_object": 0 }"#;
        assert_eq!(estimate(query, r#"{"page": {}}"#, free_input), 100);
        assert_eq!(estimate(query, r#"{"page": {"first": 3}}"#, free_input), 3);
        assert_eq!(
            estimate("{ itemsByPage(page: {}) { id } }", "{}", free_input),
            100
        );
        // `null` stays `null`, and no `page` at all is no slicing argument
        assert_eq!(
            estimate(query, r#"{"page": {"first": null}}"#, free_input),
            7
        );
        assert_eq!(estimate(query, "{}", free_input), 7);
    }

    #[test]
    fn a_list_slicing_argument_given_one_item_is_one() {
        let query = "query($ids: [ID!]) { itemsByIds(ids: $ids) { id } }";
        assert_eq!(estimate(query, r#"{"ids": ["a", "b"]}"#, "{}"), 2);
        assert_eq!(estimate(query, r#"{"ids": "123"}"#, "{}"), 1);
        assert_eq!(estimate(query, r#"{"ids": 123}"#, "{}"), 1);
        assert_eq!(
            estimate(r#"{ itemsByIds(ids: "a") { id } }"#, "{}", "{}"),
            1
        );
    }

    #[test]
    fn an_entity_costs_its_type_and_its_fields_together() {
        use super::{compile_cost_expr_for_operation, eval_cost_expr};
        use crate::config::demand_control::{
            DemandControlAbstractTypes, DemandControlDefaultCosts,
        };

        let supergraph = SupergraphState::new(&parse_schema(
            r#"
            schema
              @link(url: "https://specs.apollo.dev/link/v1.0")
              @link(url: "https://specs.apollo.dev/cost/v0.1", import: ["@cost"]) {
              query: Query
            }
            directive @cost(weight: Int!) on FIELD_DEFINITION | OBJECT
            scalar _Any
            union _Entity = Costly | Cheap
            type Query { _entities(representations: [_Any!]!): [_Entity]! }
            type Costly @cost(weight: 100) { cheap: String }
            type Cheap { expensive: String @cost(weight: 100) }
            "#,
        ));
        let operation = normalize_operation(
            &supergraph,
            &parse_operation(
                "query($r: [_Any!]!) {
                  _entities(representations: $r) {
                    ... on Costly { cheap }
                    ... on Cheap { expensive }
                  }
                }",
            ),
            None,
        )
        .unwrap()
        .operation;
        let cost = |abstract_types| {
            let expr = compile_cost_expr_for_operation(
                &operation,
                &[],
                "Query",
                None,
                &supergraph,
                10,
                &DemandControlDefaultCosts::default(),
                abstract_types,
                None,
            );
            let variables = CoerceVariablesPayload {
                variables_map: None,
            };
            eval_cost_expr(&expr, &supergraph, &variables, 1).unwrap()
        };
        // 10 entities × max(Costly 100 + 0, Cheap 1 + 100)
        assert_eq!(cost(DemandControlAbstractTypes::Max), 10 * 101);
    }

    #[test]
    fn a_type_no_fragment_names_counts_too() {
        // shape 1 + area 10: a `Circle` gets the interface's `area`, a fragment on `Square`, whose
        // `area` costs 1, doesn't make it cheaper
        assert_eq!(estimate_max("{ shape { area } }", "{}", "{}"), 11);
        assert_eq!(
            estimate_max("{ shape { area ... on Square { area } } }", "{}", "{}"),
            11
        );
        // every type named, each costs its own `area`
        let query = "{ shape { ... on Square { area } ... on Circle { area } } }";
        assert_eq!(estimate_max(query, "{}", "{}"), 11);
    }

    /// Under `max`, a field one fragment extends is in that type's group and in the others', with
    /// other sub-selections, at every level. Each is compiled once and shared, so the cost
    /// expression grows with the depth, not exponentially.
    #[test]
    fn nested_extended_fields_compile_linearly() {
        use super::{compile_cost_expr_for_operation, CostExpr};
        use crate::config::demand_control::DemandControlAbstractTypes;

        fn nodes(expr: &CostExpr, seen: &mut ahash::AHashSet<*const CostExpr>) -> usize {
            let children: Vec<&CostExpr> = match expr {
                CostExpr::Shared(shared) => {
                    if !seen.insert(Arc::as_ptr(shared)) {
                        return 1;
                    }
                    vec![shared]
                }
                CostExpr::Add(exprs) | CostExpr::Max(exprs) => exprs.iter().collect(),
                CostExpr::Mul(lhs, rhs) => vec![lhs, rhs],
                CostExpr::Cond {
                    if_true, if_false, ..
                } => vec![if_true, if_false],
                CostExpr::AnyOf { expr, .. } | CostExpr::Check(expr) => vec![expr],
                _ => vec![],
            };
            1 + children
                .into_iter()
                .map(|child| nodes(child, seen))
                .sum::<usize>()
        }

        let supergraph = SupergraphState::new(&parse_schema(&read_supergraph(FIXTURE)));
        // a scalar that costs keeps the `@include`s in the expression
        let default_costs = sonic_rs::from_str(r#"{ "scalar": 1 }"#).unwrap();
        let size = |depth: usize| {
            let mut query = String::from("query($v: Boolean!) { node { REPEAT } }");
            for _ in 0..depth {
                query = query.replace(
                    "REPEAT",
                    "id @include(if: $v) next { REPEAT } ... on NodeA { next { id @include(if: $v) } }",
                );
            }
            let query = query.replace("REPEAT", "id");
            let operation = normalize_operation(&supergraph, &parse_operation(&query), None)
                .unwrap()
                .operation;
            let expr = compile_cost_expr_for_operation(
                &operation,
                &[],
                "Query",
                None,
                &supergraph,
                10,
                &default_costs,
                DemandControlAbstractTypes::Max,
                None,
            );
            nodes(&expr, &mut Default::default())
        };
        assert_eq!(size(12) - size(11), size(11) - size(10));
    }

    #[test]
    fn required_slicing_arguments_are_checked_under_an_empty_list() {
        // `zeroParents` has a size of 0, its `names` still has to get exactly one `first`
        for abstract_types in ["sum", "max"] {
            let query = "{ zeroParents { names } }";
            assert!(try_estimate(query, "{}", "{}", abstract_types).is_err());
            let query = "{ tenParents { names } }";
            assert!(try_estimate(query, "{}", "{}", abstract_types).is_err());
            let query = "{ zeroParents { names(first: 3) } }";
            assert_eq!(try_estimate(query, "{}", "{}", abstract_types), Ok(0));
        }
    }

    #[test]
    fn an_abstract_type_costs_as_much_as_its_costliest_type() {
        // `CostlyA` has `@cost(weight: 100)`, `CostlyB` none, so it doesn't count
        for abstract_types in ["sum", "max"] {
            for query in [
                "{ costly { __typename } }",
                "{ costly { ... on CostlyA { x } } }",
            ] {
                assert_eq!(
                    estimate_with(query, "{}", "{}", abstract_types),
                    100,
                    "{query}"
                );
            }
        }
    }
}
