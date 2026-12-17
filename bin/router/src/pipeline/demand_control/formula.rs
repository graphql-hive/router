use crate::config::demand_control::DemandControlAbstractTypes;
use crate::executor::execution::demand_control::merged_selection::{
    set_key, MergedField, Scoped, SelectionGroups, Selections, SetKey,
};
use crate::executor::execution::demand_control::{
    demand_control_definition_cost, CompiledActualCostPlan, CostOptions, DemandControlEvaluation,
    DocFields, DocFragments, SetLevel,
};
use crate::executor::program::ExecutionProgram;
use crate::executor::program::{DeferBlock, Var};
use crate::executor::variables::CoercedVariables;
use crate::query_planner::federation_spec::demand_control::{
    ListSizeDirective, LiteralSize, SlicingPath,
};
use crate::query_planner::{
    planner::doc::{Doc, Field as DocField, Sel as DocSel, Ty, Value as DocValue},
    planner::plan_nodes::ConditionGroup,
    state::supergraph_state::{SupergraphDefinition, SupergraphState, TypeNode},
};
use crate::sdl::Kind;
use crate::telemetry::logging::targets;
use ahash::AHashMap;
use sonic_rs::{JsonContainerTrait, JsonValueTrait, Value};
use tracing::warn;

use std::{collections::BTreeMap, sync::Arc};

use crate::pipeline::error::{ClientPipelineError, PipelineError};

/// Size overrides threaded from a parent @listSize(sizedFields:[…]) down to children.
/// Each entry is (remaining path from the current selection, size expression).
type SizeOverrides = Vec<(Vec<String>, CostExpr)>;

/// All variables in a group must match their expected values.
pub(crate) type CostGroup = Vec<(CostVariable, bool)>;

/// The variables of a program, for a formula to find the ones it reads by name. A formula keeps
/// their ids: the operation's variables come first in the program, so an id is also a slot in
/// `CoercedVariables`.
#[derive(Clone, Copy, Default)]
pub struct ProgramVariables<'p> {
    vars: &'p [Var],
    blocks: &'p [DeferBlock],
}

impl<'p> From<&'p ExecutionProgram> for ProgramVariables<'p> {
    fn from(program: &'p ExecutionProgram) -> Self {
        Self {
            vars: &program.vars,
            blocks: &program.blocks,
        }
    }
}

impl<'p> From<&'p [Var]> for ProgramVariables<'p> {
    fn from(vars: &'p [Var]) -> Self {
        Self { vars, blocks: &[] }
    }
}

impl ProgramVariables<'_> {
    /// The id of the variable `name`. One that isn't declared gets an id without a value.
    fn id(self, name: &str) -> u16 {
        let at = self.vars.iter().position(|v| &*v.name == name);
        at.map_or(u16::MAX, |i| i as u16)
    }

    /// What `name` means in a condition: a router's own variable stands for its atoms, any other
    /// is on when it's `true`
    fn condition(self, name: &str) -> CostVariable {
        let id = self.id(name);
        match self.vars.get(id as usize) {
            Some(var) if var.none_of.is_some() => CostVariable::of(self, id),
            _ => CostVariable::Client(id),
        }
    }

    /// `group` with the variables it names looked up
    pub(crate) fn conditions(self, group: &ConditionGroup) -> CostGroup {
        let include = group.include_if.iter().map(|n| (self.condition(n), true));
        let skip = group.skip_if.iter().map(|n| (self.condition(n), false));
        include.chain(skip).collect()
    }
}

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
    /// Evaluated for its errors, like a missing slicing argument, it costs nothing. What a list
    /// of size 0 multiplies turns into this, so the checks in it still run.
    Check(Box<CostExpr>),
    /// A selection set compiled once and used in several places, evaluated once per request
    Shared(Arc<SharedCost>),
}

#[derive(Debug)]
pub(crate) struct SharedCost {
    expr: CostExpr,
    /// `CostExpr::has_checks` of `expr`, to not walk it again for each use
    has_checks: bool,
}

/// What an `@listSize` slicing argument comes to, worked out when the formula is built. One
/// that can't give a size, like a literal `null`, isn't kept.
#[derive(Clone, Debug)]
pub(crate) enum SliceArg {
    Known(u64),
    /// A variable, given for the first `step` steps of `path`
    Var {
        slot: u16,
        step: usize,
        path: Arc<SlicingPath>,
    },
}

impl SliceArg {
    /// `value` is the argument the request gives, if it does
    fn of(
        value: Option<&DocValue>,
        path: &Arc<SlicingPath>,
        variables: ProgramVariables,
    ) -> Option<Self> {
        let size = match value {
            Some(value) => path.literal_size(value, 1),
            None => LiteralSize::Known(path.missing(0)),
        };
        match size {
            LiteralSize::Known(size) => size.map(Self::Known),
            LiteralSize::Variable(name, step) => Some(Self::Var {
                slot: variables.id(name),
                step,
                path: path.clone(),
            }),
        }
    }

    fn resolve(&self, variables: &CoercedVariables) -> Option<u64> {
        match self {
            Self::Known(n) => Some(*n),
            Self::Var { slot, step, path } => match variables.at(*slot as usize) {
                Some(value) => path.json_size(value, *step),
                // not sent, so what it's written for is left out
                None => path.missing(*step - 1),
            },
        }
    }
}

/// An input object argument's cost: the literal parts summed when the formula is built, the
/// variables in it priced per request
#[derive(Clone, Debug, Default)]
pub(crate) struct InputCost {
    constant: u64,
    /// Their slots and the types they're used as
    vars: Vec<(u16, TypeNode)>,
}

impl InputCost {
    pub(crate) fn of(
        value: &DocValue,
        ty: &Ty,
        schema: &SupergraphState,
        variables: ProgramVariables,
        input_object_cost: u64,
    ) -> Self {
        let mut cost = Self::default();
        cost.add(value, ty, schema, variables, input_object_cost);
        cost
    }

    /// Adds a literal's cost. A variable in it is priced per request, see `eval`.
    fn add(
        &mut self,
        value: &DocValue,
        ty: &Ty,
        schema: &SupergraphState,
        variables: ProgramVariables,
        input_object_cost: u64,
    ) {
        match value {
            DocValue::Var(name) => self.vars.push((variables.id(name), ty.into())),
            DocValue::List(items) => {
                let Ty::List(inner) = ty.unwrap_non_null() else {
                    return;
                };
                for item in items {
                    self.add(item, inner, schema, variables, input_object_cost);
                }
            }
            DocValue::Object(fields) => {
                let Some(input) = input_object(ty, schema) else {
                    return;
                };
                self.constant = self.constant.saturating_add(input_object_cost);
                for (name, v) in fields {
                    let Some((weight, field_type)) = input_field(input, name) else {
                        continue;
                    };
                    self.constant = self.constant.saturating_add(weight);
                    self.add(v, field_type, schema, variables, input_object_cost);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn eval(
        &self,
        schema: &SupergraphState,
        variables: &CoercedVariables,
        input_object_cost: u64,
    ) -> u64 {
        self.vars.iter().fold(self.constant, |total, (slot, ty)| {
            let cost = variables
                .at(*slot as usize)
                .map(|json| json_input_cost(json, ty, schema, input_object_cost))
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
        if max_const > 0 || final_exprs.is_empty() {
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
            (Self::Const(0), other) | (other, Self::Const(0)) => other.check(),
            (Self::Const(1), other) | (other, Self::Const(1)) => other,
            (Self::Const(a), Self::Const(b)) => Self::Const(a.saturating_mul(b)),
            (lhs, rhs) => Self::Mul(Box::new(lhs), Box::new(rhs)),
        }
    }

    /// The checks in it, for free. Without any it's 0, so most lists of size 0 still are.
    fn check(self) -> Self {
        if self.has_checks() {
            Self::Check(Box::new(self))
        } else {
            Self::Const(0)
        }
    }

    /// Whether evaluating it can fail
    fn has_checks(&self) -> bool {
        match self {
            Self::Const(_) | Self::InputArgCost(_) => false,
            Self::Add(exprs) | Self::Max(exprs) => exprs.iter().any(Self::has_checks),
            Self::Mul(lhs, rhs) => lhs.has_checks() || rhs.has_checks(),
            Self::Cond {
                if_true, if_false, ..
            } => if_true.has_checks() || if_false.has_checks(),
            Self::AnyOf { expr, .. } => expr.has_checks(),
            Self::ListSize { require_one, .. } => *require_one,
            // only made for one that has some
            Self::Check(_) => true,
            Self::Shared(shared) => shared.has_checks,
        }
    }
}

pub struct DemandControlFormulaPlan {
    pub(crate) root: FormulaPlanNode,
    pub(crate) actual_cost_plan: Arc<CompiledActualCostPlan>,
    /// `default_costs.input_object`, for the input objects in variables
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
    variable_payload: &CoercedVariables,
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
    variable_payload: &CoercedVariables,
    input_object_cost: u64,
    per_subgraph: &mut BTreeMap<String, u64>,
    estimated_cost: &mut u64,
) -> Result<(), PipelineError> {
    match node {
        FormulaPlanNode::Fetch(fetch_node) => {
            let cost = Evaluator {
                schema: supergraph_state,
                variables: variable_payload,
                input_object_cost,
                shared: None,
            }
            .eval(&fetch_node.estimated_expr)?;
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

/// The meaning of a condition variable, worked out once at compile time. That includes the
/// router's own variables, which the client never sends. Each number is a variable's slot.
#[derive(Clone, Debug)]
pub(crate) enum CostVariable {
    /// A variable of the client's operation: on when it's `true`.
    Client(u16),
    /// A client variable with a default of `true`: on unless it's sent as something else.
    DefaultTrue(u16),
    /// A deferred block's variable: on unless it's sent as `false`, `null` counts as on.
    Defer(u16),
    /// A router variable that's on unless all the atoms hold.
    NoneOf(Box<[(CostVariable, bool)]>),
    /// Holds when one of the groups does: a field merged from selections under each of them.
    AnyOf(Box<[CostGroup]>),
    /// Holds whatever the variables are.
    Always,
}

impl CostVariable {
    /// The program's variable `id`, read the way the run reads it
    pub(super) fn of(variables: ProgramVariables, id: u16) -> Self {
        Self::of_var(variables, id, false)
    }

    /// The program's variable `id`. `in_defer_none` is set for an atom of a router variable
    /// that reads deferred blocks' variables, where `null` defers.
    fn of_var(variables: ProgramVariables, id: u16, in_defer_none: bool) -> Self {
        let var = &variables.vars[id as usize];
        if let Some(atoms) = &var.none_of {
            // An undeclared atom never matches either polarity in OperationRun.
            if atoms.iter().any(|&(id, _)| id == u16::MAX) {
                return Self::Always;
            }
            return Self::NoneOf(
                atoms
                    .iter()
                    .map(|&(id, wanted)| (Self::of_var(variables, id, var.defer_none), wanted))
                    .collect(),
            );
        }
        if in_defer_none && variables.blocks.iter().any(|b| b.var == Some(id)) {
            Self::Defer(id)
        } else if var.default_bool == Some(true) {
            Self::DefaultTrue(id)
        } else {
            Self::Client(id)
        }
    }

    pub(crate) fn holds(&self, vars: &CoercedVariables) -> bool {
        let value = |slot: &u16| vars.at(*slot as usize);
        match self {
            Self::Client(slot) => value(slot).is_some_and(|v| v.as_bool() == Some(true)),
            Self::DefaultTrue(slot) => value(slot).is_none_or(|v| v.as_bool() == Some(true)),
            Self::Defer(slot) => {
                value(slot).is_none_or(|v| v.is_null() || v.as_bool() == Some(true))
            }
            Self::NoneOf(atoms) => !atoms.iter().all(|(var, wanted)| var.holds(vars) == *wanted),
            Self::AnyOf(groups) => groups
                .iter()
                .any(|group| group.iter().all(|(var, wanted)| var.holds(vars) == *wanted)),
            Self::Always => true,
        }
    }
}

/// Evaluates a `CostExpr`, each `CostExpr::Shared` once
struct Evaluator<'a> {
    schema: &'a SupergraphState<'a>,
    variables: &'a CoercedVariables,
    input_object_cost: u64,
    /// The cost of each `CostExpr::Shared` so far, made on the first one, most formulas have none
    shared: Option<AHashMap<*const SharedCost, u64>>,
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
                if variable.holds(self.variables) {
                    self.eval(if_true)
                } else {
                    self.eval(if_false)
                }
            }
            CostExpr::AnyOf { groups, expr } => {
                if groups.iter().any(|group| {
                    group
                        .iter()
                        .all(|(var, wanted)| var.holds(self.variables) == *wanted)
                }) {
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
                        if let Some(resolved) = arg.resolve(self.variables) {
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
                        if let Some(resolved) = arg.resolve(self.variables) {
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
                Ok(cost.eval(self.schema, self.variables, self.input_object_cost))
            }
            CostExpr::Check(expr) => self.eval(expr).map(|_| 0),
            CostExpr::Shared(shared) => {
                let key = Arc::as_ptr(shared);
                if let Some(cost) = self.shared.as_ref().and_then(|costs| costs.get(&key)) {
                    return Ok(*cost);
                }
                let cost = self.eval(&shared.expr)?;
                self.shared.get_or_insert_default().insert(key, cost);
                Ok(cost)
            }
        }
    }
}

/// The cost formula of selections `sels` of a request text, read with the router's parser.
/// A mutation adds `default_costs.mutation`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compile_cost_expr_for_doc<'d>(
    variables: ProgramVariables<'d>,
    doc: &'d Doc<'d>,
    sels: &'d [DocSel],
    root_type_name: &'d str,
    mutation: bool,
    supergraph_state: &'d SupergraphState<'d>,
    default_list_size: usize,
    options: CostOptions,
) -> CostExpr {
    let mut walk = CostWalk {
        variables,
        doc,
        schema: supergraph_state,
        default_list_size,
        options,
        compiled: AHashMap::default(),
        grouped: false,
    };
    let sets = [(ConditionGroup::default(), sels)];
    let fields_expr = walk.set(&sets, root_type_name, &Vec::new());
    if mutation {
        let mutation_cost = CostExpr::Const(options.default_costs.mutation);
        CostExpr::add_nonzero(vec![mutation_cost, fields_expr])
    } else {
        fields_expr
    }
}

struct CostWalk<'d> {
    variables: ProgramVariables<'d>,
    doc: &'d Doc<'d>,
    schema: &'d SupergraphState<'d>,
    default_list_size: usize,
    options: CostOptions,
    /// Selection sets compiled under `max`, by what they're compiled from
    compiled: AHashMap<SetKey<'d>, CostExpr>,
    /// Compiling the fields of an abstract type's groups, which can share sub-selections.
    /// Nothing else compiles a selection set twice, so only then is it looked up.
    grouped: bool,
}

impl<'d> CostWalk<'d> {
    fn selections(&self) -> Selections<'d> {
        Selections {
            doc: self.doc,
            schema: self.schema,
            masked: &[],
        }
    }

    /// The cost of `sets` read as one selection set. Merged like the response is: a field
    /// written twice under the same conditions (directly, in fragments, or both) is one field
    /// with both sub-selections, so it costs once.
    /// With `abstract_types: max`, see `merged_set`.
    fn set(&mut self, sets: &[Scoped<'d>], parent: &'d str, overrides: &SizeOverrides) -> CostExpr {
        if self.options.abstract_types == DemandControlAbstractTypes::Max {
            return self.merged_set(sets, parent, overrides);
        }
        let doc = self.doc;
        let selections = self.selections();
        let mut fields: DocFields = Vec::new();
        let mut fragments: DocFragments = Vec::new();
        for (when, sels) in sets {
            selections.gather(
                sels,
                parent,
                SetLevel::Nested,
                when,
                &mut fields,
                &mut fragments,
            );
        }
        // What costs something, with the conditions it's under
        let mut priced: Vec<(&ConditionGroup, CostExpr)> = Vec::new();
        // Copies of a field under different conditions are priced apart, each when it's on.
        for (_, copies) in &fields {
            for (when, merged) in by_conditions(copies.iter().map(|(when, f)| (when, *f))) {
                // the conditions are the field's own, so what's under it needs no more
                let sets = unconditional(merged.iter().map(|f| doc.set(f.set)));
                priced.push((when, self.field(merged[0], &sets, parent, overrides)));
            }
        }
        // `... on T @include(if: $a)` goes to the subgraph as it is, priced only when it's on.
        for (ty, sets) in &fragments {
            for (when, sets) in by_conditions(sets.iter().map(|(when, set)| (when, *set))) {
                priced.push((when, self.set(&unconditional(sets), ty, overrides)));
            }
        }
        // One check per set of conditions
        let priced = priced
            .into_iter()
            .filter(|(_, expr)| !matches!(expr, CostExpr::Const(0)));
        let exprs = by_conditions(priced)
            .into_iter()
            .map(|(when, exprs)| {
                apply_conditions(self.variables, when, CostExpr::add_nonzero(exprs))
            })
            .collect();
        CostExpr::add_nonzero(exprs)
    }

    /// `set` with `abstract_types: max`. The fragments of an abstract type can give each of its
    /// types other fields, and an object is of one type, so it costs as much as the costliest.
    fn merged_set(
        &mut self,
        sets: &[Scoped<'d>],
        parent: &'d str,
        overrides: &SizeOverrides,
    ) -> CostExpr {
        // a size from a parent's `sizedFields` makes it compile to something else
        if !self.grouped || !overrides.is_empty() {
            return self.set_by_type(sets, parent, overrides);
        }
        let key = set_key(sets, parent);
        if let Some(expr) = self.compiled.get(&key) {
            return expr.clone();
        }
        let expr = match self.set_by_type(sets, parent, overrides) {
            expr @ CostExpr::Const(_) => expr,
            expr => CostExpr::Shared(Arc::new(SharedCost {
                has_checks: expr.has_checks(),
                expr,
            })),
        };
        self.compiled.insert(key, expr.clone());
        expr
    }

    fn set_by_type(
        &mut self,
        sets: &[Scoped<'d>],
        parent: &'d str,
        overrides: &SizeOverrides,
    ) -> CostExpr {
        let SelectionGroups {
            shared,
            groups,
            fallback,
        } = self.selections().by_type(sets, parent, SetLevel::Nested);
        let Some(fallback) = fallback else {
            let costs = groups
                .iter()
                .map(|g| self.merged_fields(&g.fields, overrides));
            return CostExpr::add_nonzero(costs.collect());
        };
        // an object of a type no fragment names gets only the fields on the parent type, so it
        // can be the costliest one too
        let definitions = &self.schema.definitions;
        let is_unnamed = |ty: &&str| {
            definitions.get(ty).is_some_and(|d| d.kind == Kind::Object)
                && !groups.iter().any(|group| group.types.contains(ty))
        };
        let possible = self.schema.all_possible_types(parent);
        let has_unnamed = possible.is_none_or(|types| types.iter().any(is_unnamed));

        let grouped = std::mem::replace(&mut self.grouped, true);
        let mut costs: Vec<_> = groups
            .iter()
            .map(|group| self.merged_fields(&group.fields, overrides))
            .collect();
        if has_unnamed {
            costs.push(self.merged_fields(&fallback, overrides));
        }
        let shared = self.merged_fields(&shared, overrides);
        self.grouped = grouped;
        CostExpr::add_nonzero(vec![shared, CostExpr::max(costs)])
    }

    fn merged_fields(&mut self, fields: &[MergedField<'d>], overrides: &SizeOverrides) -> CostExpr {
        // fields under the same conditions share one check of them
        let mut priced: Vec<(&[ConditionGroup], Vec<CostExpr>)> = Vec::new();
        for merged in fields {
            let expr = self.field(merged.field, &merged.sets, merged.parent, overrides);
            if matches!(expr, CostExpr::Const(0)) {
                continue;
            }
            let when = merged.alternatives.as_slice();
            match priced.iter_mut().find(|(w, _)| *w == when) {
                Some((_, exprs)) => exprs.push(expr),
                None => priced.push((when, vec![expr])),
            }
        }
        let costs = priced.into_iter().map(|(when, exprs)| {
            let expr = CostExpr::add_nonzero(exprs);
            match when {
                [] => expr,
                [when] => apply_conditions(self.variables, when, expr),
                // counted once when one of them holds
                any => CostExpr::AnyOf {
                    groups: any.iter().map(|w| self.variables.conditions(w)).collect(),
                    expr: Box::new(expr),
                },
            }
        });
        CostExpr::add_nonzero(costs.collect())
    }

    /// The cost of one response field, its copies' sub-selections in `sets`. The first copy's
    /// name and arguments, those of `field`, are the ones that count.
    fn field(
        &mut self,
        field: &'d DocField<'d>,
        sets: &[Scoped<'d>],
        parent: &'d str,
        overrides: &SizeOverrides,
    ) -> CostExpr {
        let doc = self.doc;
        let schema = self.schema;
        if field.name == "__typename" {
            return CostExpr::Const(0);
        }
        if field.name == "_entities" {
            return self.entities(sets, parent);
        }
        let own_override = overrides
            .iter()
            .find(|(path, _)| path.len() == 1 && path[0] == field.name)
            .map(|(_, expr)| expr.clone());
        let mut child_overrides: SizeOverrides = overrides
            .iter()
            .filter(|(path, _)| path.len() > 1 && path[0] == field.name)
            .map(|(path, expr)| (path[1..].to_vec(), expr.clone()))
            .collect();
        let args = doc.args(field.args);
        let arg = |name: &str| args.iter().find(|a| a.name == name).map(|a| &a.value);
        let field_def = schema
            .definitions
            .get(parent)
            .and_then(|def| def.fields().get(field.name));

        let mut base_parts: Vec<CostExpr> = Vec::new();
        let mut own_list_size_expr = own_override;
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
                if is_input_object_typed(arg_type, schema) {
                    base_parts.push(CostExpr::InputArgCost(InputCost::of(
                        &a.value,
                        arg_type,
                        schema,
                        self.variables,
                        self.options.default_costs.input_object,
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
                    self.variables,
                );
                if let Some(sized_fields) = &directive.sized_fields {
                    for path in sized_fields {
                        child_overrides.push((path.clone(), size_expr.clone()));
                    }
                    // the slicing arguments are checked even when the size isn't the list's own
                    base_parts.push(size_expr.check());
                } else if def.field_type.unwrap_non_null().is_list() && own_list_size_expr.is_none()
                {
                    own_list_size_expr = Some(size_expr);
                } else {
                    base_parts.push(size_expr.check());
                }
            }
            if own_list_size_expr.is_none() && def.field_type.unwrap_non_null().is_list() {
                own_list_size_expr = Some(CostExpr::Const(self.default_list_size as u64));
            }
            def.field_type.inner()
        } else {
            parent
        };

        let return_type_cost =
            demand_control_definition_cost(schema, return_type_name, &self.options.default_costs);
        let children_expr = self.set(sets, return_type_name, &child_overrides);
        let per_item = per_item_terms(return_type_cost, children_expr);
        // base + list_size × (type_cost + child_cost)
        let Some(list_size) = own_list_size_expr else {
            base_parts.extend(per_item);
            return CostExpr::add_nonzero(base_parts);
        };
        let list_cost = CostExpr::mul(list_size, CostExpr::add_nonzero(per_item));
        CostExpr::add_nonzero(vec![CostExpr::add_nonzero(base_parts), list_cost])
    }

    fn entities(&mut self, sets: &[Scoped<'d>], parent: &'d str) -> CostExpr {
        let doc = self.doc;
        // `representations` is filled in by the router at run time, not in the variables, so
        // it can't be read here. The entity list mirrors the parent list that made the
        // representations, so it's taken as the default list size, at least one: a fetch from
        // a single parent (or `list_size: 0`) is still some work.
        let entity_count = CostExpr::Const(self.default_list_size.max(1) as u64);
        let mut types: Vec<&'d str> = sets
            .iter()
            .flat_map(|(_, sels)| sels.iter())
            .filter_map(|sel| match sel {
                DocSel::Inline(i) => doc.inlines[*i as usize].cond,
                _ => None,
            })
            .collect();
        types.sort_unstable();
        types.dedup();
        let schema = self.schema;
        let default_costs = self.options.default_costs;
        let type_cost = |ty: &&str| demand_control_definition_cost(schema, ty, &default_costs);

        let is_max = self.options.abstract_types == DemandControlAbstractTypes::Max;
        let per_entity = if is_max && !types.is_empty() {
            // an entity is of one of the types: the costliest one, together with its fields
            let costs = types.iter().map(|ty| {
                let children = self.set(sets, ty, &Vec::new());
                CostExpr::add_nonzero(per_item_terms(type_cost(ty), children))
            });
            CostExpr::max(costs.collect())
        } else {
            let type_cost = types.iter().map(type_cost).max().unwrap_or(0);
            let children = self.set(sets, parent, &Vec::new());
            CostExpr::add_nonzero(per_item_terms(type_cost, children))
        };
        CostExpr::mul(entity_count, per_entity)
    }
}

/// `sets` with no conditions on them
fn unconditional<'d>(sets: impl IntoIterator<Item = &'d [DocSel]>) -> Vec<Scoped<'d>> {
    let sets = sets.into_iter();
    sets.map(|set| (ConditionGroup::default(), set)).collect()
}

/// `items` grouped by their conditions, in the order they're first seen
fn by_conditions<'c, T>(
    items: impl IntoIterator<Item = (&'c ConditionGroup, T)>,
) -> Vec<(&'c ConditionGroup, Vec<T>)> {
    let mut out: Vec<(&ConditionGroup, Vec<T>)> = Vec::with_capacity(1);
    for (when, item) in items {
        match out.iter_mut().find(|(w, _)| *w == when) {
            Some((_, group)) => group.push(item),
            None => out.push((when, vec![item])),
        }
    }
    out
}

/// What each item of a list costs, as the terms of a sum: its type's cost and its selections'.
/// Terms that cost nothing are left out.
fn per_item_terms(type_cost: u64, children: CostExpr) -> Vec<CostExpr> {
    let mut terms = Vec::with_capacity(2);
    if type_cost > 0 {
        terms.push(CostExpr::Const(type_cost));
    }
    if !matches!(children, CostExpr::Const(0)) {
        terms.push(children);
    }
    terms
}

/// `expr` under `when`, its variables read as the program defines them.
fn apply_conditions(
    variables: ProgramVariables,
    when: &ConditionGroup,
    mut expr: CostExpr,
) -> CostExpr {
    for variable in &when.include_if {
        expr = CostExpr::Cond {
            variable: variables.condition(variable),
            if_true: Box::new(expr),
            if_false: Box::new(CostExpr::Const(0)),
        };
    }
    for variable in &when.skip_if {
        expr = CostExpr::Cond {
            variable: variables.condition(variable),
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
    variables: ProgramVariables,
) -> CostExpr {
    // a slicing argument the request gives wins, `assumedSize` is for when it gives none
    let fallback_size = directive.assumed_size.unwrap_or(default_list_size);
    let Some(slicing_arguments) = &directive.slicing_arguments else {
        return CostExpr::Const(fallback_size as u64);
    };
    let args: Vec<_> = slicing_arguments
        .iter()
        .filter_map(|path| SliceArg::of(arg(path.steps.first()?), path, variables))
        .collect();
    // With `requireOneSlicingArgument` anything but exactly one is an error, at request time,
    // even with none of them on the field. Without it, none is just the fallback size.
    match (args.as_slice(), directive.require_one_slicing_argument) {
        ([], false) => return CostExpr::Const(fallback_size as u64),
        ([SliceArg::Known(size)], _) => return CostExpr::Const(*size),
        _ => {}
    }
    CostExpr::ListSize {
        field_name: field_name.to_string(),
        args,
        require_one: directive.require_one_slicing_argument,
        default: fallback_size,
    }
}

/// The input object `ty` names, `None` for a list or anything else
fn input_object<'d, 's>(
    ty: &impl InputType,
    schema: &'d SupergraphState<'s>,
) -> Option<&'d SupergraphDefinition<'s>> {
    schema
        .definitions
        .get(ty.named()?)
        .filter(|d| d.kind == Kind::InputObject)
}

/// An input object's field called `name`: its `@cost(weight)` and its type
fn input_field<'d, 's>(
    input: &'d SupergraphDefinition<'s>,
    name: &str,
) -> Option<(u64, &'d Ty<'s>)> {
    let field = input.fields.get(name)?;
    let weight = field.cost().map(|cost| cost.weight).unwrap_or(0);
    Some((weight, &field.field_type))
}

/// The two ways an input type is written: a variable's declared type is a `TypeNode`, and an
/// input object field's type is a `Ty`
trait InputType {
    /// The item type, when this is a list (null or not)
    fn list_item(&self) -> Option<&Self>;
    /// The named type, when this isn't a list (null or not)
    fn named(&self) -> Option<&str>;
}

impl InputType for TypeNode {
    fn list_item(&self) -> Option<&Self> {
        match self.unwrap_non_null() {
            TypeNode::List(item) => Some(item),
            _ => None,
        }
    }

    fn named(&self) -> Option<&str> {
        match self.unwrap_non_null() {
            TypeNode::Named(name) => Some(name),
            _ => None,
        }
    }
}

impl InputType for Ty<'_> {
    fn list_item(&self) -> Option<&Self> {
        match self.unwrap_non_null() {
            Ty::List(item) => Some(item),
            _ => None,
        }
    }

    fn named(&self) -> Option<&str> {
        match self.unwrap_non_null() {
            Ty::Named(name) => Some(name),
            _ => None,
        }
    }
}

/// A variable's JSON value, priced by its type. Every input object costs `input_object_cost` on
/// top of its fields' `@cost(weight)`, so one without `@cost` directives still uses up budget, in
/// proportion to the depth and breadth of the values passed in.
fn json_input_cost(
    value: &Value,
    ty: &impl InputType,
    schema: &SupergraphState,
    input_object_cost: u64,
) -> u64 {
    if value.is_null() {
        return 0;
    }
    if let Some(array) = value.as_array() {
        let Some(item_type) = ty.list_item() else {
            return 0;
        };
        return array
            .iter()
            .map(|item| json_input_cost(item, item_type, schema, input_object_cost))
            .fold(0, u64::saturating_add);
    }
    // Only an object has fields to price, so the type is only looked up for one.
    let Some(object) = value.as_object() else {
        return 0;
    };
    let Some(input) = input_object(ty, schema) else {
        return 0;
    };
    object
        .iter()
        .filter_map(|(name, field_value)| {
            let (weight, field_type) = input_field(input, name)?;
            let nested = json_input_cost(field_value, field_type, schema, input_object_cost);
            Some(weight.saturating_add(nested))
        })
        .fold(input_object_cost, u64::saturating_add)
}

pub(crate) fn is_input_object_typed(value_type: &Ty, supergraph_state: &SupergraphState) -> bool {
    supergraph_state
        .definitions
        .get(value_type.inner())
        .is_some_and(|d| d.kind == Kind::InputObject)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::demand_control::DemandControlConfig;
    use crate::pipeline::demand_control::runtime::DemandControlRuntime;
    use crate::query_planner::{
        planner::doc::{self, Parsed},
        tests::testkit::{read_supergraph, read_supergraph_state},
        PlannerSchemas, PlanningInput,
    };
    use crate::telemetry::metrics::Metrics;

    #[test]
    fn defer_conditions_distinguish_null_from_missing_defaults() {
        let default = CostVariable::DefaultTrue(0);
        let defer = CostVariable::Defer(0);
        for (json, expected) in [
            ("{}", (true, true)),
            (r#"{"d":null}"#, (false, true)),
            (r#"{"d":false}"#, (false, false)),
            (r#"{"d":true}"#, (true, true)),
        ] {
            let vars = CoercedVariables::unchecked_for(["d"].into_iter(), json.as_bytes());
            assert_eq!(
                (default.holds(&vars), defer.holds(&vars)),
                expected,
                "{json}"
            );
        }
    }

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
        let supergraph = read_supergraph_state(FIXTURE);
        let parsed = Parsed::new(query.to_string().into()).unwrap();
        let input = PlanningInput {
            parsed: &parsed,
            name: None,
            labels: 0,
            rejected: &[],
            reuse: false,
            defer: query.contains("@defer"),
        };
        let program = PlannerSchemas::new(&read_supergraph(FIXTURE))
            .unwrap()
            .program(&input, None, |_| usize::MAX, None)
            .unwrap();
        let root_type = if query.trim_start().starts_with("mutation") {
            "Mutation"
        } else {
            "Query"
        };
        let plan = runtime.compile_program(&program, parsed.doc(), None, root_type, &supergraph);
        let names = program.vars.iter().map(|v| &*v.name);
        let variables = CoercedVariables::unchecked_for(names, variables.as_bytes());
        evaluate_formula_plan(&plan, &supergraph, &variables)
            .map(|evaluation| evaluation.estimated_cost)
            .map_err(|error| error.to_string())
    }

    fn supergraph_of(sdl: &str) -> SupergraphState<'_> {
        SupergraphState::new(&crate::sdl::parse(sdl).unwrap())
    }

    /// The formula of a query's text, with a default list size of 10
    fn compile(supergraph: &SupergraphState, doc: &Doc, options: CostOptions) -> CostExpr {
        let sels = doc.set(doc.ops[0].set);
        let variables = Default::default();
        compile_cost_expr_for_doc(
            variables, doc, sels, "Query", false, supergraph, 10, options,
        )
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
        let supergraph = supergraph_of(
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
        );
        let query = "query($r: [_Any!]!) {
          _entities(representations: $r) {
            ... on Costly { cheap }
            ... on Cheap { expensive }
          }
        }";
        let cost = |abstract_types| {
            let options = CostOptions {
                abstract_types,
                ..Default::default()
            };
            let expr = compile(&supergraph, &doc::parse(query).unwrap(), options);
            let mut evaluator = Evaluator {
                schema: &supergraph,
                variables: &CoercedVariables::default(),
                input_object_cost: 1,
                shared: None,
            };
            evaluator.eval(&expr).unwrap()
        };
        // 10 entities × max(Costly 100 + 0, Cheap 1 + 100)
        assert_eq!(cost(DemandControlAbstractTypes::Max), 10 * 101);
        // the costliest type and every field
        assert_eq!(cost(DemandControlAbstractTypes::Sum), 10 * 200);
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
        fn nodes(expr: &CostExpr, seen: &mut ahash::AHashSet<*const SharedCost>) -> usize {
            let children: Vec<&CostExpr> = match expr {
                CostExpr::Shared(shared) => {
                    if !seen.insert(Arc::as_ptr(shared)) {
                        return 1;
                    }
                    vec![&shared.expr]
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

        let supergraph = read_supergraph_state(FIXTURE);
        let options = CostOptions {
            // a scalar that costs keeps the `@include`s in the expression
            default_costs: sonic_rs::from_str(r#"{ "scalar": 1 }"#).unwrap(),
            abstract_types: DemandControlAbstractTypes::Max,
        };
        let size = |depth: usize| {
            let mut query = String::from("query($v: Boolean!) { node { REPEAT } }");
            for _ in 0..depth {
                query = query.replace(
                    "REPEAT",
                    "id @include(if: $v) next { REPEAT } ... on NodeA { next { id @include(if: $v) } }",
                );
            }
            let query = query.replace("REPEAT", "id");
            let expr = compile(&supergraph, &doc::parse(&query).unwrap(), options);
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

    /// `... on Shape` inside `... on Square` is on a `Square`, whose `area` costs 1, not the 10
    /// of the interface's
    #[test]
    fn a_wider_fragment_keeps_the_object_type() {
        for abstract_types in ["sum", "max"] {
            for query in [
                "{ shape { ... on Square { ... on Shape { a: area } } } }",
                "query($v: Boolean!) { shape { ... on Square { ... on Shape @include(if: $v) { a: area } } } }",
            ] {
                let cost = estimate_with(query, r#"{"v": true}"#, "{}", abstract_types);
                // a `Circle` gets nothing: shape 1 + the Square's area 1
                assert_eq!(cost, 1 + 1, "{abstract_types}: {query}");
            }
        }
    }

    /// Each part of a `@defer` is priced too, and a type's fields count as its own there
    #[test]
    fn deferred_fragments_cost_as_the_costliest_member() {
        let query = "{
          messages {
            payload {
              ... on StoreCreated @defer { nameAllLocales { locale value } }
              ... on StoreNameSet @defer { nameAllLocales { locale value } }
            }
          }
        }";
        let plain = query.replace("@defer", "");
        for abstract_types in ["sum", "max"] {
            assert_eq!(
                estimate_with(query, "{}", LIKE_A_SCALAR_COUNTER, abstract_types),
                estimate_with(&plain, "{}", LIKE_A_SCALAR_COUNTER, abstract_types),
            );
        }
    }

    /// Each slicing argument is read from its own variable's slot, whatever the order they're
    /// defined in, and one that isn't sent takes the operation's default before the schema's
    #[test]
    fn slicing_arguments_are_read_from_their_slots() {
        let query = "query($last: Int, $first: Int) { items(first: $first, last: $last) { id } }";
        assert_eq!(estimate(query, r#"{"first": 4}"#, "{}"), 4);
        assert_eq!(estimate(query, r#"{"last": 9, "first": 4}"#, "{}"), 9);
        // inside a literal object: `Page.first` defaults to 100
        let query = "query($x: Int, $n: Int) { itemsByPage(page: { first: $n }) { id } a: items(first: $x) { id } }";
        let free_input = r#"{ "input_object": 0 }"#;
        assert_eq!(estimate(query, r#"{"x": 1, "n": 3}"#, free_input), 3 + 1);
        assert_eq!(estimate(query, r#"{"x": 1}"#, free_input), 100 + 1);
    }

    /// Most lists have a size of 0 without a default one. What's in them is left out of the
    /// formula, unless it has a check.
    #[test]
    fn a_list_of_size_0_keeps_only_its_checks() {
        let size = || CostExpr::ListSize {
            field_name: "f".to_string(),
            args: vec![SliceArg::Known(1), SliceArg::Known(2)],
            require_one: false,
            default: 0,
        };
        let zero = CostExpr::mul(CostExpr::Const(0), size());
        assert!(matches!(zero, CostExpr::Const(0)), "{zero:?}");
        let mut required = size();
        if let CostExpr::ListSize { require_one, .. } = &mut required {
            *require_one = true;
        }
        let checked = CostExpr::mul(CostExpr::Const(0), CostExpr::Add(vec![size(), required]));
        assert!(matches!(checked, CostExpr::Check(_)), "{checked:?}");
    }
}
