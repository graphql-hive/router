use crate::executor::execution::demand_control::CompiledActualCostPlan;
use crate::executor::execution::demand_control::DemandControlEvaluation;
use crate::executor::execution::demand_control::{demand_control_definition_cost, doc_conditions};
use crate::executor::execution::plan::{CoerceVariablesPayload, VariablesMap};
use crate::pipeline::validation::fast::to_graphql_tools_value;
use crate::query_planner::federation_spec::demand_control::ListSizeDirective;
use crate::query_planner::{
    ast::value::Value as AstValue,
    planner::doc::{Doc, Field as DocField, Sel as DocSel},
    planner::plan_nodes::{display_run_if, ConditionGroup},
    state::supergraph_state::{SupergraphDefinition, SupergraphState, TypeNode},
};
use crate::telemetry::logging::targets;
use sonic_rs::{JsonContainerTrait, JsonValueTrait, Value};
use tracing::warn;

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
        args: Vec<(AstValue, Vec<String>)>, // (argument value, path within value)
        require_one: bool,
        default: usize,
    },
    /// Cost of an input-object argument evaluated from the variable value at request time.
    InputArgCost {
        value: AstValue,
        value_type: TypeNode,
    },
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

    /// Build a Mul with constant-folding.
    fn mul(lhs: Self, rhs: Self) -> Self {
        match (&lhs, &rhs) {
            (Self::Const(0), _) | (_, Self::Const(0)) => Self::Const(0),
            (Self::Const(1), _) => rhs,
            (_, Self::Const(1)) => lhs,
            (Self::Const(a), Self::Const(b)) => Self::Const(a.saturating_mul(*b)),
            _ => Self::Mul(Box::new(lhs), Box::new(rhs)),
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
                    .map(|(v, path)| match v {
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
        }
    }
}

pub struct DemandControlFormulaPlan {
    pub(crate) root: FormulaPlanNode,
    pub(crate) actual_cost_plan: Arc<CompiledActualCostPlan>,
}

pub(crate) enum FormulaPlanNode {
    Fetch(FormulaFetchNode),
    Aggregate(Vec<FormulaPlanNode>),
}

pub(crate) struct FormulaFetchNode {
    pub(crate) service_name: String,
    pub(crate) estimated_expr: CostExpr,
}

pub(crate) fn evaluate_formula_plan(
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
    per_subgraph: &mut BTreeMap<String, u64>,
    estimated_cost: &mut u64,
) -> Result<(), PipelineError> {
    match node {
        FormulaPlanNode::Fetch(fetch_node) => {
            let cost = eval_cost_expr(
                &fetch_node.estimated_expr,
                supergraph_state,
                variable_payload,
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
) -> Result<u64, PipelineError> {
    match expr {
        CostExpr::Const(n) => Ok(*n),
        CostExpr::Add(exprs) => {
            let mut total = 0u64;
            for e in exprs {
                total =
                    total.saturating_add(eval_cost_expr(e, supergraph_state, variable_payload)?);
            }
            Ok(total)
        }
        CostExpr::Mul(lhs, rhs) => {
            let lhs = eval_cost_expr(lhs, supergraph_state, variable_payload)?;
            let rhs = eval_cost_expr(rhs, supergraph_state, variable_payload)?;
            Ok(lhs.saturating_mul(rhs))
        }
        CostExpr::Cond {
            variable,
            if_true,
            if_false,
        } => {
            if variable_payload.variable_equals_true(variable) {
                eval_cost_expr(if_true, supergraph_state, variable_payload)
            } else {
                eval_cost_expr(if_false, supergraph_state, variable_payload)
            }
        }
        CostExpr::AnyOf { groups, expr } => {
            let is_true = |name: &str| variable_payload.variable_equals_true(name);
            if groups.iter().any(|group| group.holds(is_true)) {
                eval_cost_expr(expr, supergraph_state, variable_payload)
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
                for (value, path) in args {
                    if let Some(resolved) = resolve_integer_value(value, path, variable_payload) {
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
                for (value, path) in args {
                    if let Some(resolved) = resolve_integer_value(value, path, variable_payload) {
                        max_value = Some(match max_value {
                            Some(current_max) => current_max.max(resolved),
                            None => resolved,
                        });
                    }
                }

                Ok(max_value.unwrap_or(*default as u64))
            }
        }
        CostExpr::InputArgCost { value, value_type } => Ok(estimate_input_value_cost(
            value,
            value_type,
            supergraph_state,
            &variable_payload.variables_map,
        )),
    }
}

/// The cost formula of selections `sels` of a request text, read with the router's parser.
/// A mutation adds 10.
pub(crate) fn compile_cost_expr_for_doc(
    doc: &Doc<'_>,
    sels: &[DocSel],
    root_type_name: &str,
    mutation: bool,
    supergraph_state: &SupergraphState,
    default_list_size: usize,
) -> CostExpr {
    let mut walk = CostWalk {
        doc,
        s: supergraph_state,
        default_list_size,
        visited: Vec::new(),
    };
    let fields_expr = walk.set(sels, root_type_name, &Vec::new());
    if mutation {
        CostExpr::add_nonzero(vec![CostExpr::Const(10), fields_expr])
    } else {
        fields_expr
    }
}

struct CostWalk<'d> {
    doc: &'d Doc<'d>,
    s: &'d SupergraphState,
    default_list_size: usize,
    /// fragments being walked, so a spread of one inside itself stops
    visited: Vec<&'d str>,
}

impl<'d> CostWalk<'d> {
    fn set(&mut self, sels: &[DocSel], parent: &str, overrides: &SizeOverrides) -> CostExpr {
        let doc = self.doc;
        let mut exprs = Vec::new();
        for &sel in sels {
            // a literal `if:` that leaves it out costs nothing
            let Some((include_if, skip_if)) = doc_conditions(doc, doc.sel_dirs(sel)) else {
                continue;
            };
            let expr = match sel {
                DocSel::Field(i) => {
                    let field = &doc.fields[i as usize];
                    let own = overrides
                        .iter()
                        .find(|(path, _)| path.len() == 1 && path[0] == field.name)
                        .map(|(_, expr)| expr.clone());
                    let inherited: SizeOverrides = overrides
                        .iter()
                        .filter(|(path, _)| path.len() > 1 && path[0] == field.name)
                        .map(|(path, expr)| (path[1..].to_vec(), expr.clone()))
                        .collect();
                    self.field(field, parent, own, inherited)
                }
                // `... on T @include(if: $a)` goes to the subgraph as it is, costed only when on
                DocSel::Inline(i) => {
                    let inline = &doc.inlines[i as usize];
                    self.set(
                        doc.set(inline.set),
                        inline.cond.unwrap_or(parent),
                        overrides,
                    )
                }
                DocSel::Spread(i) => {
                    let name = doc.spreads[i as usize].name;
                    if self.visited.contains(&name) {
                        continue;
                    }
                    let Some(frag) = doc.frags.iter().find(|f| f.name == name) else {
                        continue;
                    };
                    self.visited.push(name);
                    let expr = self.set(doc.set(frag.set), frag.cond, overrides);
                    self.visited.pop();
                    expr
                }
            };
            exprs.push(apply_conditions(&include_if, &skip_if, expr));
        }
        CostExpr::add_nonzero(exprs)
    }

    fn field(
        &mut self,
        field: &'d DocField<'d>,
        parent: &str,
        override_list_size: Option<CostExpr>,
        mut child_overrides: SizeOverrides,
    ) -> CostExpr {
        let doc = self.doc;
        if field.name == "__typename" {
            return CostExpr::Const(0);
        }
        if field.name == "_entities" {
            return self.entities(field, parent);
        }
        let args = doc.args(field.args);
        let arg = |name: &str| {
            args.iter()
                .find(|a| a.name == name)
                .map(|a| AstValue::from(&to_graphql_tools_value(&a.value)))
        };
        let field_def = self
            .s
            .definitions
            .get(parent)
            .and_then(|def| def.fields().get(field.name));

        let mut base_parts: Vec<CostExpr> = Vec::new();
        let mut own_list_size_expr = override_list_size;
        let return_type_name = if let Some(def) = field_def {
            let mut base_cost = def.cost.as_ref().map(|c| c.weight).unwrap_or(0);
            for a in args {
                if let Some(cost) = def.cost_by_arguments.get(a.name) {
                    base_cost = base_cost.saturating_add(cost.weight);
                }
                // only `input Something` arguments can have `@cost` on their fields: scalars,
                // enums and scalar lists always cost 0
                let Some(arg_type) = def.argument_types.get(a.name) else {
                    continue;
                };
                if is_input_object_typed(arg_type, self.s) {
                    base_parts.push(CostExpr::InputArgCost {
                        value: AstValue::from(&to_graphql_tools_value(&a.value)),
                        value_type: arg_type.clone(),
                    });
                }
            }
            if base_cost > 0 {
                base_parts.insert(0, CostExpr::Const(base_cost));
            }
            if let Some(directive) = &def.list_size {
                let size_expr = compile_cost_expr_for_list_size(
                    directive,
                    field.name,
                    arg,
                    self.default_list_size,
                );
                if let Some(sized_fields) = &directive.sized_fields {
                    for path in sized_fields {
                        child_overrides.push((path.clone(), size_expr.clone()));
                    }
                } else if def.field_type.is_list() && own_list_size_expr.is_none() {
                    own_list_size_expr = Some(size_expr);
                }
            }
            if own_list_size_expr.is_none() && def.field_type.is_list() {
                own_list_size_expr = Some(CostExpr::Const(self.default_list_size as u64));
            }
            def.field_type.inner_type()
        } else {
            parent
        };

        let return_type_cost = demand_control_definition_cost(self.s, return_type_name);
        let children_expr = self.set(doc.set(field.set), return_type_name, &child_overrides);
        let mut per_item = Vec::new();
        if return_type_cost > 0 {
            per_item.push(CostExpr::Const(return_type_cost));
        }
        if !matches!(children_expr, CostExpr::Const(0)) {
            per_item.push(children_expr);
        }
        // base + list_size × (type_cost + child_cost)
        let Some(list_size) = own_list_size_expr else {
            base_parts.extend(per_item);
            return CostExpr::add_nonzero(base_parts);
        };
        let list_cost = CostExpr::mul(list_size, CostExpr::add_nonzero(per_item));
        CostExpr::add_nonzero(vec![CostExpr::add_nonzero(base_parts), list_cost])
    }

    fn entities(&mut self, field: &'d DocField<'d>, parent: &str) -> CostExpr {
        let doc = self.doc;
        // `representations` is filled in by the router at run time, not in the variables, so
        // it can't be read here. The entity list mirrors the parent list that made the
        // representations, so it's taken as the default list size, at least one: a fetch from
        // a single parent (or `list_size: 0`) is still some work.
        let entity_count = CostExpr::Const(self.default_list_size.max(1) as u64);
        let sels = doc.set(field.set);
        let entity_type_cost = sels
            .iter()
            .filter_map(|sel| match sel {
                DocSel::Inline(i) => doc.inlines[*i as usize].cond,
                _ => None,
            })
            .map(|ty| demand_control_definition_cost(self.s, ty))
            .max()
            .unwrap_or(0);
        let children = self.set(sels, parent, &Vec::new());
        let mut per_entity = Vec::new();
        if entity_type_cost > 0 {
            per_entity.push(CostExpr::Const(entity_type_cost));
        }
        if !matches!(children, CostExpr::Const(0)) {
            per_entity.push(children);
        }
        CostExpr::mul(entity_count, CostExpr::add_nonzero(per_entity))
    }
}

fn apply_conditions(
    include_if: &Option<String>,
    skip_if: &Option<String>,
    mut expr: CostExpr,
) -> CostExpr {
    if let Some(include_if) = include_if {
        expr = CostExpr::Cond {
            variable: include_if.clone(),
            if_true: Box::new(expr),
            if_false: Box::new(CostExpr::Const(0)),
        };
    }
    if let Some(skip_if) = skip_if {
        expr = CostExpr::Cond {
            variable: skip_if.clone(),
            if_true: Box::new(CostExpr::Const(0)),
            if_false: Box::new(expr),
        };
    }
    expr
}

fn compile_cost_expr_for_list_size(
    directive: &ListSizeDirective,
    field_name: &str,
    arg: impl Fn(&str) -> Option<AstValue>,
    default_list_size: usize,
) -> CostExpr {
    if let Some(assumed_size) = directive.assumed_size {
        return CostExpr::Const(assumed_size as u64);
    }
    let Some(slicing_arguments) = &directive.slicing_arguments else {
        return CostExpr::Const(default_list_size as u64);
    };
    let args: Vec<_> = slicing_arguments
        .iter()
        .filter_map(|segments| Some((arg(&segments[0])?, segments[1..].to_vec())))
        .collect();
    // With `requireOneSlicingArgument` it's always checked at request time, so "exactly one
    // slicing argument" holds (0 or 2+ is an error), even with none of them on the field.
    // Without it, no slicing argument is just the default size.
    if !directive.require_one_slicing_argument && args.is_empty() {
        return CostExpr::Const(default_list_size as u64);
    }
    CostExpr::ListSize {
        field_name: field_name.to_string(),
        args,
        require_one: directive.require_one_slicing_argument,
        default: default_list_size,
    }
}

pub(crate) fn estimate_input_value_cost(
    value: &AstValue,
    value_type: &TypeNode,
    supergraph_state: &SupergraphState,
    variables_map: &Option<VariablesMap>,
) -> u64 {
    match value {
        AstValue::Variable(var_name) => variables_map
            .as_ref()
            .and_then(|variables| variables.get(var_name))
            .map(|json_value| {
                estimate_input_json_value_cost(json_value, value_type, supergraph_state)
            })
            .unwrap_or(0),
        AstValue::Object(object) => estimate_input_object_cost(
            object.iter().map(|(key, value)| (key.as_str(), value)),
            value_type,
            supergraph_state,
            |nested_value, nested_type| {
                estimate_input_value_cost(
                    nested_value,
                    nested_type,
                    supergraph_state,
                    variables_map,
                )
            },
        ),
        AstValue::List(values) => match value_type.unwrap_non_null() {
            TypeNode::List(inner_type) => values
                .iter()
                .map(|item| {
                    estimate_input_value_cost(item, inner_type, supergraph_state, variables_map)
                })
                .sum(),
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
) -> u64 {
    if value.is_null() {
        return 0;
    }

    if let Some(array) = value.as_array() {
        return match value_type.unwrap_non_null() {
            TypeNode::List(inner_type) => array
                .iter()
                .map(|item| estimate_input_json_value_cost(item, inner_type, supergraph_state))
                .sum(),
            _ => 0,
        };
    }

    if let Some(object) = value.as_object() {
        return estimate_input_object_cost(
            object.iter(),
            value_type,
            supergraph_state,
            |nested_value, nested_type| {
                estimate_input_json_value_cost(nested_value, nested_type, supergraph_state)
            },
        );
    }

    0
}

fn estimate_input_object_cost<'a, V, I, F>(
    fields: I,
    value_type: &TypeNode,
    supergraph_state: &SupergraphState,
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
        .sum::<u64>()
        // Every input object instance contributes a default cost of 1 in
        // addition to any per-field `@cost(weight)` contributions, so an
        // input object without `@cost` directives still consumes budget
        // proportional to the depth/breadth of the values being passed in.
        .saturating_add(1)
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

fn resolve_integer_value(
    value: &AstValue,
    path: &[String],
    variable_payload: &CoerceVariablesPayload,
) -> Option<u64> {
    match value {
        AstValue::Int(v) => {
            if path.is_empty() {
                Some((*v).max(0) as u64)
            } else {
                None
            }
        }
        AstValue::List(items) => {
            if path.is_empty() {
                Some(items.len() as u64)
            } else {
                None
            }
        }
        AstValue::Variable(var_name) => {
            let value = variable_payload
                .variables_map
                .as_ref()
                .and_then(|variables| variables.get(var_name))?;
            resolve_integer_from_json_value(value, path)
        }
        AstValue::Object(object) => {
            let (head, tail) = path.split_first()?;

            let nested_value = object.get(head)?;
            resolve_integer_value(nested_value, tail, variable_payload)
        }
        _ => None,
    }
}

fn resolve_integer_from_json_value(value: &Value, path: &[String]) -> Option<u64> {
    if let Some((head, tail)) = path.split_first() {
        let object = value.as_object()?;
        let nested = object.get(head)?;
        return resolve_integer_from_json_value(nested, tail);
    }

    if let Some(v) = value.as_u64() {
        return Some(v);
    }

    if let Some(v) = value.as_i64() {
        return Some(v.max(0) as u64);
    }

    if let Some(arr) = value.as_array() {
        return Some(arr.len() as u64);
    }

    None
}
