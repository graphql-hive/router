use crate::executor::execution::demand_control::CompiledActualCostPlan;
use crate::executor::execution::demand_control::DemandControlEvaluation;
use crate::executor::execution::demand_control::{
    demand_control_definition_cost, gather, DocFields, DocFragments,
};
use crate::executor::execution::plan::{CoerceVariablesPayload, VariablesMap};
use crate::fast_exec::ExecutionProgram;
use crate::query_planner::federation_spec::demand_control::ListSizeDirective;
use crate::query_planner::{
    planner::doc::{Doc, Field as DocField, Sel as DocSel, Ty, Value as DocValue},
    planner::plan_nodes::ConditionGroup,
    state::supergraph_state::{SupergraphDefinition, SupergraphState, TypeNode},
};
use crate::sdl::Kind;
use crate::telemetry::logging::targets;
use sonic_rs::{JsonContainerTrait, JsonValueTrait, Value};
use tracing::warn;

use std::{collections::BTreeMap, fmt, sync::Arc};

use crate::pipeline::error::{ClientPipelineError, PipelineError};

/// Size overrides threaded from a parent @listSize(sizedFields:[…]) down to children.
/// Each entry is (remaining path from the current selection, size expression).
type SizeOverrides = Vec<(Vec<String>, CostExpr)>;

/// All variables in a group must match their expected values.
pub(crate) type CostGroup = Vec<(CostVariable, bool)>;

pub(crate) fn client_conditions(group: ConditionGroup) -> CostGroup {
    let include = group
        .include_if
        .into_iter()
        .map(|n| (CostVariable::Client(n.into()), true));
    let skip = group
        .skip_if
        .into_iter()
        .map(|n| (CostVariable::Client(n.into()), false));
    include.chain(skip).collect()
}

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
        variable: CostVariable,
        if_true: Box<CostExpr>,
        if_false: Box<CostExpr>,
    },
    /// `expr` when any of the groups holds, 0 otherwise. Like a fetch's `run_if`.
    AnyOf {
        groups: Vec<CostGroup>,
        expr: Box<CostExpr>,
    },
    /// Integer resolved from request variables (list size via slicing arguments).
    ListSize {
        field_name: String,
        args: Vec<SliceArg>,
        require_one: bool,
        default: usize,
    },
    /// Cost of an input-object argument evaluated from the variable value at request time.
    InputArgCost(InputCost),
}

/// What an `@listSize` slicing argument comes to, worked out when the formula is built
#[derive(Clone, Debug)]
pub(crate) enum SliceArg {
    Known(u64),
    /// a variable, and the path into its value
    Var(String, Vec<String>),
    /// not a number, a list or a variable: it never counts
    Unknown,
}

impl SliceArg {
    /// `value` at `path` (an argument's `@listSize` path after the argument name)
    fn of(value: &DocValue, path: &[String]) -> Self {
        match value {
            DocValue::Var(name) => Self::Var(name.to_string(), path.to_vec()),
            DocValue::Int(v) if path.is_empty() => Self::Known((*v).max(0) as u64),
            DocValue::List(items) if path.is_empty() => Self::Known(items.len() as u64),
            DocValue::Object(fields) => {
                let Some((head, tail)) = path.split_first() else {
                    return Self::Unknown;
                };
                match fields.iter().find(|(k, _)| *k == head) {
                    Some((_, v)) => Self::of(v, tail),
                    None => Self::Unknown,
                }
            }
            _ => Self::Unknown,
        }
    }

    fn resolve(&self, variable_payload: &CoerceVariablesPayload) -> Option<u64> {
        match self {
            Self::Known(n) => Some(*n),
            Self::Var(name, path) => {
                let value = variable_payload.variables_map.as_ref()?.get(name)?;
                resolve_integer_from_json_value(value, path)
            }
            Self::Unknown => None,
        }
    }
}

/// An input object argument's cost: the literal parts summed when the formula is built, the
/// variables in it priced per request
#[derive(Clone, Debug, Default)]
pub(crate) struct InputCost {
    constant: u64,
    vars: Vec<(String, TypeNode)>,
}

impl InputCost {
    pub(crate) fn of(value: &DocValue, ty: &Ty, s: &SupergraphState) -> Self {
        let mut cost = Self::default();
        cost.add(value, ty, s);
        cost
    }

    fn add(&mut self, value: &DocValue, ty: &Ty, s: &SupergraphState) {
        match value {
            DocValue::Var(name) => self.vars.push((name.to_string(), ty.into())),
            DocValue::List(items) => {
                let Ty::List(inner) = ty.unwrap_non_null() else {
                    return;
                };
                for item in items {
                    self.add(item, inner, s);
                }
            }
            DocValue::Object(fields) => {
                let Some(input) = input_object(ty, s) else {
                    return;
                };
                // every input object counts 1, on top of its fields' `@cost`
                self.constant = self.constant.saturating_add(1);
                for (name, v) in fields {
                    let Some(field) = input.fields.get(*name) else {
                        continue;
                    };
                    let weight = field.cost().map(|c| c.weight).unwrap_or(0);
                    self.constant = self.constant.saturating_add(weight);
                    self.add(v, &field.field_type, s);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn eval(&self, s: &SupergraphState, variables: &Option<VariablesMap>) -> u64 {
        self.vars.iter().fold(self.constant, |total, (name, ty)| {
            let cost = variables
                .as_ref()
                .and_then(|v| v.get(name))
                .map(|json| estimate_variable_cost(json, ty, s))
                .unwrap_or(0);
            total.saturating_add(cost)
        })
    }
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
                f.write_str("(if ")?;
                write_atom(f, variable, true)?;
                write!(f, " then {if_true} else {if_false})")
            }
            Self::AnyOf { groups, expr } => {
                f.write_str("(if ")?;
                write_any_of(f, groups)?;
                write!(f, " then {expr} else 0)")
            }
            Self::ListSize {
                field_name: _,
                args,
                require_one,
                default,
            } => {
                let parts: Vec<String> = args
                    .iter()
                    .map(|arg| match arg {
                        SliceArg::Var(name, path) if path.is_empty() => format!("${name}"),
                        SliceArg::Var(name, path) => format!("${name}.{}", path.join(".")),
                        SliceArg::Known(n) => n.to_string(),
                        SliceArg::Unknown => "?".to_string(),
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
            Self::InputArgCost(cost) => match cost.vars.as_slice() {
                [(name, _)] if cost.constant == 0 => write!(f, "inputCost(${name})"),
                _ => write!(f, "inputCost({{...}})"),
            },
        }
    }
}

/// A condition as `ConditionGroup` prints it: `$a`, `!$a`. `Always` is a literal, not a variable.
fn write_atom(f: &mut fmt::Formatter<'_>, var: &CostVariable, wanted: bool) -> fmt::Result {
    match (var, wanted) {
        (CostVariable::Always, wanted) => write!(f, "{wanted}"),
        (var, true) => write!(f, "${var}"),
        (var, false) => write!(f, "!${var}"),
    }
}

/// `groups` the way `display_run_if` prints them: `$a || ($b && !$c)`, `false` for none. A
/// group lists what has to be on before what has to be off.
fn write_any_of(f: &mut fmt::Formatter<'_>, groups: &[CostGroup]) -> fmt::Result {
    if groups.is_empty() {
        return f.write_str("false");
    }
    for (i, group) in groups.iter().enumerate() {
        if i > 0 {
            f.write_str(" || ")?;
        }
        let parenthesize = groups.len() > 1 && group.len() > 1;
        if parenthesize {
            f.write_str("(")?;
        }
        let mut first = true;
        for wanted in [true, false] {
            for (var, _) in group.iter().filter(|(_, w)| *w == wanted) {
                if !first {
                    f.write_str(" && ")?;
                }
                first = false;
                write_atom(f, var, wanted)?;
            }
        }
        if parenthesize {
            f.write_str(")")?;
        }
    }
    Ok(())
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

/// The meaning of a condition variable, worked out once at compile time. That includes the
/// router's own variables, which the client never sends. Only diagnostics print the compact
/// prefixes.
#[derive(Clone, Debug)]
pub(crate) enum CostVariable {
    /// A variable of the client's operation: on when it's `true`.
    Client(Box<str>),
    /// A client variable with a default of `true`: on unless it's sent as something else.
    DefaultTrue(Box<str>),
    /// A deferred block's variable: on unless it's sent as `false`, `null` counts as on.
    Defer(Box<str>),
    /// A router variable that's on unless all the atoms hold.
    NoneOf(Box<[(CostVariable, bool)]>),
    /// Holds whatever the variables are.
    Always,
}

impl CostVariable {
    /// The router's own variable called `name` (`None` for a client's), as the program defines it.
    pub(crate) fn router_variable(program: &ExecutionProgram, name: &str) -> Option<Self> {
        let id = program
            .vars
            .iter()
            .position(|v| v.none_of.is_some() && &*v.name == name)?;
        Some(Self::from_program(program, id as u16, false))
    }

    /// What `name` means in a condition: the router's variable of that name, else the client's.
    fn named(program: &ExecutionProgram, name: &str) -> Self {
        Self::router_variable(program, name).unwrap_or_else(|| Self::Client(name.into()))
    }

    pub(super) fn from_program(program: &ExecutionProgram, id: u16, defer_none: bool) -> Self {
        let var = &program.vars[id as usize];
        if let Some(atoms) = &var.none_of {
            // An undeclared atom never matches either polarity in OperationRun.
            if atoms.iter().any(|&(id, _)| id == u16::MAX) {
                return Self::Always;
            }
            return Self::NoneOf(
                atoms
                    .iter()
                    .map(|&(id, wanted)| (Self::from_program(program, id, var.defer_none), wanted))
                    .collect(),
            );
        }
        if defer_none && program.blocks.iter().any(|b| b.var == Some(id)) {
            Self::Defer(var.name.clone())
        } else if var.default_bool == Some(true) {
            Self::DefaultTrue(var.name.clone())
        } else {
            Self::Client(var.name.clone())
        }
    }

    pub(crate) fn holds(&self, vars: &Option<VariablesMap>) -> bool {
        let value = |name: &str| vars.as_ref().and_then(|v| v.get(name));
        match self {
            Self::Client(name) => value(name).is_some_and(|v| v.as_bool() == Some(true)),
            Self::DefaultTrue(name) => value(name).is_none_or(|v| v.as_bool() == Some(true)),
            Self::Defer(name) => {
                value(name).is_none_or(|v| v.is_null() || v.as_bool() == Some(true))
            }
            Self::NoneOf(atoms) => !atoms.iter().all(|(var, wanted)| var.holds(vars) == *wanted),
            Self::Always => true,
        }
    }
}

#[test]
fn defer_conditions_distinguish_null_from_missing_defaults() {
    let default = CostVariable::DefaultTrue("d".into());
    let defer = CostVariable::Defer("d".into());
    for (json, expected) in [
        ("{}", (true, true)),
        (r#"{"d":null}"#, (false, true)),
        (r#"{"d":false}"#, (false, false)),
        (r#"{"d":true}"#, (true, true)),
    ] {
        let vars = Some(sonic_rs::from_str(json).unwrap());
        assert_eq!(
            (default.holds(&vars), defer.holds(&vars)),
            expected,
            "{json}"
        );
    }
}

#[test]
fn conditions_display_without_a_condition_group() {
    use CostVariable::{Always, Client, DefaultTrue, Defer, NoneOf};
    let expr = |groups: Vec<CostGroup>| CostExpr::AnyOf {
        groups,
        expr: Box::new(CostExpr::Const(7)),
    };
    // `Always` is a literal, not a variable named `true`
    let cond = CostExpr::Cond {
        variable: Always,
        if_true: Box::new(CostExpr::Const(1)),
        if_false: Box::new(CostExpr::Const(0)),
    };
    assert_eq!(cond.to_string(), "(if true then 1 else 0)");
    assert_eq!(expr(vec![]).to_string(), "(if false then 7 else 0)");
    assert_eq!(
        expr(vec![vec![(Always, true)], vec![(Always, false)]]).to_string(),
        "(if true || false then 7 else 0)"
    );
    // includes before skips, a group is parenthesized only next to another one
    let group = vec![
        (Client("s".into()), false),
        (DefaultTrue("d".into()), true),
        (Defer("f".into()), true),
    ];
    assert_eq!(
        expr(vec![group.clone()]).to_string(),
        "(if $?d && $??f && !$s then 7 else 0)"
    );
    assert_eq!(
        expr(vec![group, vec![(Client("a".into()), true)]]).to_string(),
        "(if ($?d && $??f && !$s) || $a then 7 else 0)"
    );
    let none_of = NoneOf(vec![(Client("a".into()), true), (Client("b".into()), false)].into());
    assert_eq!(
        expr(vec![vec![(none_of, false)]]).to_string(),
        "(if !$~+a,-b then 7 else 0)"
    );
}

impl fmt::Display for CostVariable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Client(name) => f.write_str(name),
            Self::DefaultTrue(name) => write!(f, "?{name}"),
            Self::Defer(name) => write!(f, "??{name}"),
            Self::Always => f.write_str("true"),
            Self::NoneOf(atoms) => {
                f.write_str("~")?;
                for (i, (var, wanted)) in atoms.iter().enumerate() {
                    if i != 0 {
                        f.write_str(",")?;
                    }
                    write!(f, "{}{var}", if *wanted { '+' } else { '-' })?;
                }
                Ok(())
            }
        }
    }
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
            if variable.holds(&variable_payload.variables_map) {
                eval_cost_expr(if_true, supergraph_state, variable_payload)
            } else {
                eval_cost_expr(if_false, supergraph_state, variable_payload)
            }
        }
        CostExpr::AnyOf { groups, expr } => {
            if groups.iter().any(|group| {
                group
                    .iter()
                    .all(|(var, wanted)| var.holds(&variable_payload.variables_map) == *wanted)
            }) {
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
                for arg in args {
                    if let Some(resolved) = arg.resolve(variable_payload) {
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
                    if let Some(resolved) = arg.resolve(variable_payload) {
                        max_value = Some(match max_value {
                            Some(current_max) => current_max.max(resolved),
                            None => resolved,
                        });
                    }
                }

                Ok(max_value.unwrap_or(*default as u64))
            }
        }
        CostExpr::InputArgCost(cost) => {
            Ok(cost.eval(supergraph_state, &variable_payload.variables_map))
        }
    }
}

/// The cost formula of selections `sels` of a request text, read with the router's parser.
/// A mutation adds 10.
pub(crate) fn compile_cost_expr_for_doc(
    program: &ExecutionProgram,
    doc: &Doc<'_>,
    sels: &[DocSel],
    root_type_name: &str,
    mutation: bool,
    supergraph_state: &SupergraphState,
    default_list_size: usize,
) -> CostExpr {
    let walk = CostWalk {
        program,
        doc,
        s: supergraph_state,
        default_list_size,
    };
    let fields_expr = walk.set(&[sels], root_type_name, &Vec::new());
    if mutation {
        CostExpr::add_nonzero(vec![CostExpr::Const(10), fields_expr])
    } else {
        fields_expr
    }
}

struct CostWalk<'d> {
    program: &'d ExecutionProgram,
    doc: &'d Doc<'d>,
    s: &'d SupergraphState<'d>,
    default_list_size: usize,
}

impl<'d> CostWalk<'d> {
    /// The cost of `sets` read as one selection set. Merged like the response is: a field
    /// written twice under the same conditions (directly, in fragments, or both) is one field
    /// with both sub-selections, so it costs once.
    fn set(&self, sets: &[&'d [DocSel]], parent: &str, overrides: &SizeOverrides) -> CostExpr {
        let doc = self.doc;
        let mut fields: DocFields = Vec::new();
        let mut fragments: DocFragments = Vec::new();
        let always = ConditionGroup::default();
        for &sels in sets {
            gather(
                doc,
                sels,
                parent,
                false,
                &always,
                &mut fields,
                &mut fragments,
                &[],
            );
        }
        // what costs, by the conditions it's under: one check per set of conditions
        let mut by_when: Vec<(&ConditionGroup, Vec<CostExpr>)> = Vec::with_capacity(1);
        let mut add = |when, expr| {
            if matches!(expr, CostExpr::Const(0)) {
                return;
            }
            match by_when.iter_mut().find(|(w, _)| *w == when) {
                Some((_, exprs)) => exprs.push(expr),
                None => by_when.push((when, vec![expr])),
            }
        };
        // copies under different conditions are priced apart, each when it's on
        for (_, copies) in &fields {
            for (when, merged) in by_conditions(copies) {
                let name = merged[0].name;
                let own = overrides
                    .iter()
                    .find(|(path, _)| path.len() == 1 && path[0] == name)
                    .map(|(_, expr)| expr.clone());
                let inherited: SizeOverrides = overrides
                    .iter()
                    .filter(|(path, _)| path.len() > 1 && path[0] == name)
                    .map(|(path, expr)| (path[1..].to_vec(), expr.clone()))
                    .collect();
                add(when, self.field(&merged, parent, own, inherited));
            }
        }
        // `... on T @include(if: $a)` goes to the subgraph as it is, costed only when on
        for (ty, sets) in &fragments {
            for (when, sets) in by_conditions(sets) {
                add(when, self.set(&sets, ty, overrides));
            }
        }
        let exprs = by_when
            .into_iter()
            .map(|(when, exprs)| apply_conditions(self.program, when, CostExpr::add_nonzero(exprs)))
            .collect();
        CostExpr::add_nonzero(exprs)
    }

    /// `merged`: the copies of one response field, the first one's name and arguments count
    fn field(
        &self,
        merged: &[&'d DocField<'d>],
        parent: &str,
        override_list_size: Option<CostExpr>,
        mut child_overrides: SizeOverrides,
    ) -> CostExpr {
        let doc = self.doc;
        let field = merged[0];
        if field.name == "__typename" {
            return CostExpr::Const(0);
        }
        if field.name == "_entities" {
            return self.entities(field, parent);
        }
        let args = doc.args(field.args);
        let arg = |name: &str| args.iter().find(|a| a.name == name).map(|a| &a.value);
        let field_def = self
            .s
            .definitions
            .get(parent)
            .and_then(|def| def.fields().get(field.name));

        let mut base_parts: Vec<CostExpr> = Vec::new();
        let mut own_list_size_expr = override_list_size;
        let return_type_name = if let Some(def) = field_def {
            let mut base_cost = def.cost().map(|c| c.weight).unwrap_or(0);
            for a in args {
                if let Some(cost) = def.argument_cost(a.name) {
                    base_cost = base_cost.saturating_add(cost.weight);
                }
                // only `input Something` arguments can have `@cost` on their fields: scalars,
                // enums and scalar lists always cost 0
                let Some(arg_type) = def.argument_type(a.name) else {
                    continue;
                };
                if is_input_object_typed(arg_type, self.s) {
                    base_parts.push(CostExpr::InputArgCost(InputCost::of(
                        &a.value, arg_type, self.s,
                    )));
                }
            }
            if base_cost > 0 {
                base_parts.insert(0, CostExpr::Const(base_cost));
            }
            if let Some(directive) = def.list_size() {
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
                } else if def.field_type.unwrap_non_null().is_list() && own_list_size_expr.is_none()
                {
                    own_list_size_expr = Some(size_expr);
                }
            }
            if own_list_size_expr.is_none() && def.field_type.unwrap_non_null().is_list() {
                own_list_size_expr = Some(CostExpr::Const(self.default_list_size as u64));
            }
            def.field_type.inner()
        } else {
            parent
        };

        let return_type_cost = demand_control_definition_cost(self.s, return_type_name);
        let child_sets: Vec<&[DocSel]> = merged.iter().map(|f| doc.set(f.set)).collect();
        let children_expr = self.set(&child_sets, return_type_name, &child_overrides);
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

    fn entities(&self, field: &'d DocField<'d>, parent: &str) -> CostExpr {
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
        let children = self.set(&[sels], parent, &Vec::new());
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

/// `items` grouped by their conditions, in the order they're first seen
fn by_conditions<T: Copy>(items: &[(ConditionGroup, T)]) -> Vec<(&ConditionGroup, Vec<T>)> {
    let mut out: Vec<(&ConditionGroup, Vec<T>)> = Vec::with_capacity(1);
    for (when, item) in items {
        match out.iter_mut().find(|(w, _)| *w == when) {
            Some((_, group)) => group.push(*item),
            None => out.push((when, vec![*item])),
        }
    }
    out
}

/// `expr` under `when`, its variables read as the program defines them.
fn apply_conditions(
    program: &ExecutionProgram,
    when: &ConditionGroup,
    mut expr: CostExpr,
) -> CostExpr {
    for variable in &when.include_if {
        expr = CostExpr::Cond {
            variable: CostVariable::named(program, variable),
            if_true: Box::new(expr),
            if_false: Box::new(CostExpr::Const(0)),
        };
    }
    for variable in &when.skip_if {
        expr = CostExpr::Cond {
            variable: CostVariable::named(program, variable),
            if_true: Box::new(CostExpr::Const(0)),
            if_false: Box::new(expr),
        };
    }
    expr
}

fn compile_cost_expr_for_list_size<'a>(
    directive: &ListSizeDirective,
    field_name: &str,
    arg: impl Fn(&str) -> Option<&'a DocValue<'a>>,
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
        .filter_map(|segments| Some(SliceArg::of(arg(&segments[0])?, &segments[1..])))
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

/// A variable's value, priced by the variable's declared type
fn estimate_variable_cost(
    value: &Value,
    value_type: &TypeNode,
    supergraph_state: &SupergraphState,
) -> u64 {
    if value.is_null() {
        return 0;
    }
    if let Some(array) = value.as_array() {
        return match value_type.unwrap_non_null() {
            TypeNode::List(inner) => array
                .iter()
                .map(|item| estimate_variable_cost(item, inner, supergraph_state))
                .sum(),
            _ => 0,
        };
    }
    let (Some(object), TypeNode::Named(type_name)) =
        (value.as_object(), value_type.unwrap_non_null())
    else {
        return 0;
    };
    let Some(input) = supergraph_state
        .definitions
        .get(type_name.as_str())
        .filter(|d| d.kind == Kind::InputObject)
    else {
        return 0;
    };
    estimate_input_object_cost(object.iter(), input, |nested_value, nested_type| {
        estimate_input_json_value_cost(nested_value, nested_type, supergraph_state)
    })
}

/// A value inside an input object, priced by its field's type
fn estimate_input_json_value_cost(
    value: &Value,
    value_type: &Ty,
    supergraph_state: &SupergraphState,
) -> u64 {
    if value.is_null() {
        return 0;
    }
    if let Some(array) = value.as_array() {
        return match value_type.unwrap_non_null() {
            Ty::List(inner) => array
                .iter()
                .map(|item| estimate_input_json_value_cost(item, inner, supergraph_state))
                .sum(),
            _ => 0,
        };
    }
    // only an object has fields to price: look the type up only for one
    let Some(object) = value.as_object() else {
        return 0;
    };
    let Some(input) = input_object(value_type, supergraph_state) else {
        return 0;
    };
    estimate_input_object_cost(object.iter(), input, |nested_value, nested_type| {
        estimate_input_json_value_cost(nested_value, nested_type, supergraph_state)
    })
}

/// The input object `ty` names, `None` for a list or anything else
fn input_object<'d, 's>(
    ty: &Ty,
    supergraph_state: &'d SupergraphState<'s>,
) -> Option<&'d SupergraphDefinition<'s>> {
    let Ty::Named(type_name) = ty.unwrap_non_null() else {
        return None;
    };
    supergraph_state
        .definitions
        .get(*type_name)
        .filter(|d| d.kind == Kind::InputObject)
}

fn estimate_input_object_cost<'a, V, I, F>(
    fields: I,
    input_object: &SupergraphDefinition,
    nested_cost: F,
) -> u64
where
    V: 'a,
    I: Iterator<Item = (&'a str, &'a V)>,
    F: Fn(&V, &Ty) -> u64,
{
    fields
        .filter_map(|(field_name, field_value)| {
            let input_field = input_object.fields.get(field_name)?;
            let field_cost = input_field.cost().map(|cost| cost.weight).unwrap_or(0);
            Some(field_cost.saturating_add(nested_cost(field_value, &input_field.field_type)))
        })
        .sum::<u64>()
        // Every input object instance contributes a default cost of 1 in
        // addition to any per-field `@cost(weight)` contributions, so an
        // input object without `@cost` directives still consumes budget
        // proportional to the depth/breadth of the values being passed in.
        .saturating_add(1)
}

pub(crate) fn is_input_object_typed(value_type: &Ty, supergraph_state: &SupergraphState) -> bool {
    supergraph_state
        .definitions
        .get(value_type.inner())
        .is_some_and(|d| d.kind == Kind::InputObject)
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
