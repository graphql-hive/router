use std::collections::BTreeMap;
use std::sync::Arc;

use super::formula::{MISSING_TRUE, NONE_OF, NULL_OR_MISSING_TRUE};
use crate::config::demand_control::{
    DemandControlActualCostMode, DemandControlConfig, DemandControlExposeHeadersConfig,
    DemandControlMode,
};
use crate::executor::execution::demand_control::{
    compile_actual_response_shape_cost_plan_from_doc, compile_actual_subgraph_cost_plan,
    CompiledActualCostPlan, DemandControlEvaluation, DemandControlExecutionActualCostContext,
    DemandControlExecutionContext, DemandControlExecutionOperationContext,
    DemandControlExecutionSubgraphsContext,
};
use crate::executor::execution::plan::CoerceVariablesPayload;
use crate::executor::executors::common::body_query;
use crate::executor::hooks::on_supergraph_load::SupergraphSnapshot;
use crate::fast_exec::program::{RequestKind, RequestTemplate, RunConditions};
use crate::fast_exec::ExecutionProgram;
use crate::query_planner::planner::doc::{self, Doc, OpKind};
use crate::query_planner::planner::plan_nodes::ConditionGroup;
use crate::query_planner::state::supergraph_state::{OperationKind, SupergraphState};
use crate::telemetry::logging::targets;
use crate::telemetry::metrics::demand_control_metrics::DemandControlResultCode;
use crate::telemetry::metrics::Metrics;
use crate::telemetry::traces::spans::graphql::GraphQLSpanOperationIdentity;
use ahash::{HashMap as AHashMap, HashMapExt};
use http::{HeaderName, HeaderValue};
use tracing::{debug, info, warn};

use crate::pipeline::error::{ClientPipelineError, PipelineError};

use super::formula::{
    compile_cost_expr_for_doc, evaluate_formula_plan, CostExpr, DemandControlFormulaPlan,
    FormulaFetchNode, FormulaPlanNode,
};

pub struct DemandControlRuntime {
    config: DemandControlConfig,
    expose_headers_flags: Arc<DemandControlExposeHeadersConfig>,
    metrics: Arc<Metrics>,
}

impl DemandControlRuntime {
    pub fn from_config(
        config: Option<&DemandControlConfig>,
        metrics: Arc<Metrics>,
    ) -> Option<Self> {
        let config = config?;

        if !config.enabled {
            debug!(target: targets::DEMAND_CONTROL, "demand control is disabled");

            return None;
        }

        info!(
            target: targets::DEMAND_CONTROL,
            operation_mode = ?config.operation_cost.mode,
            operation_max_cost = config.operation_cost.max,
            subgraph_budget_mode = ?config.subgraphs_budget.mode,
            default_list_size = ?&config.default_list_size,
            actual_cost_mode = ?config.actual_cost_mode,
            "demand control enabled"
        );

        if config.operation_cost.mode == DemandControlMode::Enforce {
            if config.operation_cost.max == 0 {
                warn!(
                    target: targets::DEMAND_CONTROL,
                    "demand control is in enforce mode with a max cost of 0; all operations with non-zero cost will be rejected"
                );
            }

            if config.default_list_size.all.is_none()
                && config.default_list_size.subgraphs.is_none()
            {
                warn!(
                    target: targets::DEMAND_CONTROL,
                    "demand control is in enforce mode without a default list_size; list fields without an @listSize directive are estimated as 0 and may be under-counted"
                );
            }
        }

        Some(Self {
            expose_headers_flags: Arc::new(config.operation_cost.expose_headers.clone()),
            config: config.clone(),
            metrics,
        })
    }
}

impl DemandControlRuntime {
    pub fn evaluate<'exec>(
        &self,
        supergraph: &'exec SupergraphSnapshot,
        variable_payload: &'exec CoerceVariablesPayload,
        compiled_plan: &'exec DemandControlFormulaPlan,
        operation_identity: GraphQLSpanOperationIdentity<'exec>,
    ) -> Result<DemandControlExecutionContext, PipelineError> {
        let operation_name = operation_identity.name;

        let evaluation = evaluate_formula_plan(
            compiled_plan,
            &supergraph.schemas().supergraph_state,
            variable_payload,
        )?;

        let max_cost = self.config.operation_cost.max;
        let estimated_exceeds_max = evaluation.estimated_cost > max_cost;

        self.metrics.demand_control.record_estimated_cost(
            evaluation.estimated_cost,
            &if estimated_exceeds_max {
                DemandControlResultCode::CostEstimatedTooExpensive
            } else {
                DemandControlResultCode::CostOk
            },
            operation_name,
        );

        if estimated_exceeds_max {
            match self.config.operation_cost.mode {
                DemandControlMode::Enforce => {
                    warn!(
                        target: targets::DEMAND_CONTROL,
                        operation_name = ?operation_name,
                        estimated_cost = evaluation.estimated_cost,
                        max_cost,
                        "rejecting operation: estimated cost exceeds configured max cost"
                    );

                    let mut err_extra_headers: Vec<(HeaderName, HeaderValue)> = vec![];
                    if let Some(header_name) = &self.expose_headers_flags.estimated {
                        err_extra_headers.push((
                            header_name.get_header_ref().to_owned(),
                            evaluation.estimated_cost.into(),
                        ));
                    }

                    if let Some(header_name) = &self.expose_headers_flags.max {
                        err_extra_headers
                            .push((header_name.get_header_ref().to_owned(), max_cost.into()));
                    }

                    return Err(ClientPipelineError::CostEstimatedTooExpensive {
                        response_headers: err_extra_headers,
                    }
                    .into());
                }
                DemandControlMode::Measure => {
                    warn!(
                        target: targets::DEMAND_CONTROL,
                        operation_name = ?operation_name,
                        estimated_cost = evaluation.estimated_cost,
                        max_cost,
                        "measure mode: operation would be rejected in enforce mode"
                    );
                }
            }
        }

        Ok(DemandControlExecutionContext {
            metrics_recorder: self.metrics.demand_control.recorder(),
            actual: DemandControlExecutionActualCostContext {
                cost_mode: self.config.actual_cost_mode,
                cost_plan: compiled_plan.actual_cost_plan.clone(),
                supergraph: supergraph.clone(),
            },
            operation: DemandControlExecutionOperationContext {
                operation_max_cost: max_cost,
                expose_headers_flags: self.expose_headers_flags.clone(),
            },
            subgraphs: DemandControlExecutionSubgraphsContext {
                enforcement_mode: self.config.subgraphs_budget.mode,
                blocked_subgraphs: self.list_blocked_subgraphs(&evaluation),
                blocked_subgraphs_enforcement_mode: self.config.subgraphs_budget.mode,
            },
            evaluation,
        })
    }
}

impl DemandControlRuntime {
    fn default_list_size_for_subgraph(&self, subgraph_name: &str) -> usize {
        let default_list_size_cfg = &self.config.default_list_size;

        default_list_size_cfg
            .subgraphs
            .as_ref()
            .and_then(|subgraphs| subgraphs.get(subgraph_name))
            .copied()
            .or(default_list_size_cfg.all)
            .unwrap_or(0)
    }

    /// Returns a list of subgraphs that have exceeded their list size limit, based on static estimation.
    /// This will later be used in order to block subgraphs from being executed, during execution.
    ///
    /// Key is the subgraph name, value is the limit that was exceeded (max).
    #[inline]
    fn list_blocked_subgraphs(
        &self,
        evaluation: &DemandControlEvaluation,
    ) -> BTreeMap<String, u64> {
        let mut over_limit = BTreeMap::new();
        let subgraph_config = &self.config.subgraphs_budget;
        let default_subgraph_max = subgraph_config.all.as_ref();
        let subgraphs_overrides = subgraph_config.subgraphs.as_ref();

        for (subgraph, estimated_cost) in evaluation.per_subgraph.as_ref() {
            let subgraph_override_max =
                subgraphs_overrides.and_then(|subgraphs| subgraphs.get(subgraph.as_str()));
            let maybe_subgraph_max = subgraph_override_max
                .or(default_subgraph_max)
                .map(|cfg| *cfg as u64);

            if let Some(subgraph_max) = maybe_subgraph_max {
                if *estimated_cost > subgraph_max {
                    debug!(
                        target: targets::DEMAND_CONTROL,
                        subgraph_name = subgraph.as_str(),
                        estimated_cost,
                        subgraph_max,
                        "subgraph call will be blocked during execution due to estimated cost exceeding limit"
                    );
                    over_limit.insert(subgraph.clone(), subgraph_max);
                }
            }
        }

        over_limit
    }

    /// The cost formula of every subgraph request the program sends, read from its text, and
    /// how the actual cost is counted. Made once per plan, cached with it.
    pub(crate) fn compile_program(
        &self,
        program: &ExecutionProgram,
        doc: &Doc,
        operation_name: Option<&str>,
        root_type_name: &str,
        supergraph_state: &SupergraphState,
    ) -> DemandControlFormulaPlan {
        let by_subgraph = self.config.actual_cost_mode == DemandControlActualCostMode::BySubgraph;
        let mut actual_by_request = AHashMap::new();
        let mut nodes = Vec::with_capacity(program.requests.len());
        for (i, request) in program.requests.iter().enumerate() {
            // the request's operation, read back from its `{"query":"…","variables":{` head
            let Some((_, text)) = body_query(&request.body_prefix) else {
                continue;
            };
            let Ok(document) = doc::parse_printed(&text) else {
                // our own text should always read back; if it doesn't, price the fetch out
                // of reach instead of letting it through for free
                debug_assert!(false, "subgraph request text doesn't parse: {text}");
                tracing::error!(text = %text, "demand control can't read a subgraph request");
                nodes.push(FormulaPlanNode::Fetch(FormulaFetchNode {
                    service_name: request.sg_name.to_string(),
                    estimated_expr: CostExpr::Const(u64::MAX),
                }));
                continue;
            };
            let Some(op) = document.ops.first() else {
                continue;
            };
            let kind = match op.kind {
                OpKind::Mutation => OperationKind::Mutation,
                OpKind::Subscription => OperationKind::Subscription,
                OpKind::Query | OpKind::Shorthand => OperationKind::Query,
            };
            let root_type = supergraph_state.expect_root_type_name(Some(&kind));
            if by_subgraph {
                let mut plan =
                    compile_actual_subgraph_cost_plan(&document, root_type, supergraph_state);
                if program.vars.iter().any(|v| v.none_of.is_some()) {
                    plan.rename_variables(&|name| {
                        let var = program
                            .vars
                            .iter()
                            .position(|v| v.none_of.is_some() && *v.name == *name)?;
                        Some(cond_name(program, var as u16, false))
                    });
                }
                actual_by_request.insert(i as u64, plan);
            }
            let mut estimated_expr =
                self.request_cost(program, request, &document, &kind, supergraph_state);
            // entities under a field the client's @skip/@include leave out aren't asked for
            if let RequestKind::Entities(aliases) = &request.kind {
                if let Some(groups) = entity_groups(program, doc, operation_name, aliases) {
                    estimated_expr = CostExpr::AnyOf {
                        groups,
                        expr: Box::new(estimated_expr),
                    };
                }
            }
            nodes.push(FormulaPlanNode::Fetch(FormulaFetchNode {
                service_name: request.sg_name.to_string(),
                estimated_expr,
            }));
        }

        let actual_cost_plan = if by_subgraph {
            CompiledActualCostPlan::BySubgraph(actual_by_request)
        } else {
            CompiledActualCostPlan::ByResponseShape(
                compile_actual_response_shape_cost_plan_from_doc(
                    doc,
                    operation_name,
                    root_type_name,
                    supergraph_state,
                    &program.masked,
                ),
            )
        };

        DemandControlFormulaPlan {
            root: FormulaPlanNode::Aggregate(nodes),
            actual_cost_plan: Arc::new(actual_cost_plan),
        }
    }

    /// What one request costs, nothing when its conditions keep it from going out
    fn request_cost(
        &self,
        program: &ExecutionProgram,
        request: &RequestTemplate,
        document: &Doc,
        kind: &OperationKind,
        supergraph_state: &SupergraphState,
    ) -> CostExpr {
        let root_type = supergraph_state.expect_root_type_name(Some(kind));
        let mutation = matches!(kind, OperationKind::Mutation);
        let default_list_size = self.default_list_size_for_subgraph(&request.sg_name);
        let cost = |sels| {
            compile_cost_expr_for_doc(
                document,
                sels,
                root_type,
                mutation,
                supergraph_state,
                default_list_size,
            )
        };
        let items = document.set(document.ops[0].set);
        // an alias that's off costs nothing, so each one is costed on its own. The text has
        // the aliases in order, one `_entities` field each
        if let RequestKind::Entities(aliases) = &request.kind {
            if aliases.iter().any(|a| a.when.is_some()) && aliases.len() == items.len() {
                let costs = items.iter().zip(aliases.iter()).map(|(item, alias)| {
                    let expr = router_vars(program, cost(std::slice::from_ref(item)));
                    when_cost(program, &alias.when, expr)
                });
                return CostExpr::Add(costs.collect());
            }
        }
        let expr = router_vars(program, cost(items));
        when_cost(program, &request.when, expr)
    }
}

/// When entities of `aliases` can be there at all: any way the client's operation reaches one of
/// their paths, each with the @skip/@include of the fields and fragments on the way. `None`:
/// always (a path with no conditions, or one we can't follow).
fn entity_groups(
    program: &ExecutionProgram,
    doc: &Doc,
    operation_name: Option<&str>,
    aliases: &[crate::fast_exec::program::Alias],
) -> Option<Vec<ConditionGroup>> {
    let op = match operation_name {
        Some(name) => doc.ops.iter().find(|op| op.name == Some(name))?,
        None => doc.ops.first()?,
    };
    let mut out = Vec::new();
    for path in aliases.iter().flat_map(|a| a.paths.iter()) {
        let mut keys = Vec::with_capacity(path.len());
        let mut class = program.root_class;
        for step in path.iter() {
            let key = program
                .classes
                .get(class as usize)?
                .keys
                .get(step.field as usize)?;
            keys.push(key.name());
            class = key.child;
        }
        if keys.is_empty() {
            return None;
        }
        let found = out.len();
        path_groups(
            doc,
            op.set,
            &keys,
            &mut (Vec::new(), Vec::new()),
            &mut out,
            0,
        );
        if out.len() == found {
            return None; // a path the client's text doesn't spell (a planner alias): always
        }
    }
    crate::query_planner::planner::plan_nodes::any_of(out)
}

/// Every way `set` reaches `keys`, as the conditions on the way (`entity_groups`). A key the
/// client's text doesn't have, like the planner's own `org` for a `@requires`, lives wherever its
/// parent does, so it takes the parent's conditions. `false` when `set` has no `keys[0]` at all.
fn path_groups<'d>(
    doc: &'d Doc<'d>,
    set: doc::Range,
    keys: &[&str],
    on: &mut (Vec<String>, Vec<String>),
    out: &mut Vec<ConditionGroup>,
    depth: u32,
) -> bool {
    // validated: no fragment cycles, but stay bounded anyway
    if depth > 256 {
        return true;
    }
    let mut found = false;
    for &sel in doc.set(set) {
        let mark = (on.0.len(), on.1.len());
        if !push_conds(doc, doc.sel_dirs(sel), on) {
            on.0.truncate(mark.0);
            on.1.truncate(mark.1);
            continue;
        }
        match sel {
            doc::Sel::Field(i) => {
                let f = &doc.fields[i as usize];
                if f.alias.unwrap_or(f.name) == keys[0] {
                    found = true;
                    let rest = &keys[1..];
                    if rest.is_empty() || !path_groups(doc, f.set, rest, on, out, depth + 1) {
                        out.extend(ConditionGroup::new(on.0.clone(), on.1.clone()));
                    }
                }
            }
            doc::Sel::Inline(i) => {
                found |= path_groups(doc, doc.inlines[i as usize].set, keys, on, out, depth + 1)
            }
            doc::Sel::Spread(i) => {
                let name = doc.spreads[i as usize].name;
                if let Some(fr) = doc.frags.iter().rfind(|fr| fr.name == name) {
                    found |= path_groups(doc, fr.set, keys, on, out, depth + 1);
                }
            }
        }
        on.0.truncate(mark.0);
        on.1.truncate(mark.1);
    }
    found
}

/// `@include`/`@skip` of a selection into `on`; `false` when a literal one leaves it out
fn push_conds(doc: &Doc, dirs: &[doc::Dir], on: &mut (Vec<String>, Vec<String>)) -> bool {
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
            doc::Value::Var(v) if include => on.0.push(v.to_string()),
            doc::Value::Var(v) => on.1.push(v.to_string()),
            doc::Value::Bool(b) if *b != include => return false,
            _ => {}
        }
    }
    true
}

/// A request's text reads the router's own variables in `@include`/`@skip` too, the client
/// never sends them: each `Cond` on one becomes the client's conditions for either side
fn router_vars(program: &ExecutionProgram, expr: CostExpr) -> CostExpr {
    if !program.vars.iter().any(|v| v.none_of.is_some()) {
        return expr;
    }
    let mut expr = expr;
    walk(program, &mut expr);
    return expr;

    fn walk(program: &ExecutionProgram, expr: &mut CostExpr) {
        match expr {
            CostExpr::Add(items) => items.iter_mut().for_each(|e| walk(program, e)),
            CostExpr::Mul(a, b) => {
                walk(program, a);
                walk(program, b);
            }
            CostExpr::AnyOf { expr, .. } => walk(program, expr),
            CostExpr::Cond {
                variable,
                if_true,
                if_false,
            } => {
                walk(program, if_true);
                walk(program, if_false);
                let own = program
                    .vars
                    .iter()
                    .position(|v| v.none_of.is_some() && *v.name == **variable);
                let Some(var) = own else {
                    return;
                };
                let side = |wanted: bool, e: &CostExpr| CostExpr::AnyOf {
                    groups: atom_groups(program, var as u16, wanted),
                    expr: Box::new(e.clone()),
                };
                *expr = CostExpr::Add(vec![side(true, if_true), side(false, if_false)]);
            }
            CostExpr::Const(_) | CostExpr::ListSize { .. } | CostExpr::InputArgCost(_) => {}
        }
    }
}

/// `expr` only when one of the program's conditions in `when` holds
fn when_cost(program: &ExecutionProgram, when: &RunConditions, expr: CostExpr) -> CostExpr {
    let Some(ids) = when else {
        return expr;
    };
    // one group per condition: a router variable stays one name, so many of them in one
    // condition don't multiply the groups
    let mut groups = Vec::new();
    for &id in ids.iter() {
        let (mut include_if, mut skip_if) = (Vec::new(), Vec::new());
        for &(var, wanted) in program.conds[id as usize].iter() {
            let name = cond_name(program, var, false);
            match wanted {
                true => include_if.push(name),
                false => skip_if.push(name),
            }
        }
        groups.extend(ConditionGroup::new(include_if, skip_if));
    }
    CostExpr::AnyOf {
        groups,
        expr: Box::new(expr),
    }
}

/// When variable `var` is `wanted`, as groups of the client's variables (any of them)
fn atom_groups(program: &ExecutionProgram, var: u16, wanted: bool) -> Vec<ConditionGroup> {
    let name = cond_name(program, var, false);
    let (include_if, skip_if) = match wanted {
        true => (vec![name], vec![]),
        false => (vec![], vec![name]),
    };
    ConditionGroup::new(include_if, skip_if)
        .into_iter()
        .collect()
}

/// How a condition group names variable `var`. The router's own variables aren't in the
/// request: one is true when not all of its `none_of` hold, written out as `NONE_OF`.
/// `defer_none`: it's an atom of a `none_of` made by `@defer(if:)`.
fn cond_name(program: &ExecutionProgram, var: u16, defer_none: bool) -> String {
    let v = &program.vars[var as usize];
    let Some(atoms) = &v.none_of else {
        // read like the run does: a `@defer(if: $d)` variable not sent is true (its default),
        // and sent as null it's true too in the conditions `@defer(if:)` makes
        let defer_var = program.blocks.iter().any(|b| b.var == Some(var));
        return match (defer_none && defer_var, v.default_bool == Some(true)) {
            (true, _) => format!("{NULL_OR_MISSING_TRUE}{}", v.name),
            (false, true) => format!("{MISSING_TRUE}{}", v.name),
            (false, false) => v.name.to_string(),
        };
    };
    let mut name = NONE_OF.to_string();
    for (i, &(a, w)) in atoms.iter().enumerate() {
        if i > 0 {
            name.push(',');
        }
        name.push(if w { '+' } else { '-' });
        name.push_str(&cond_name(program, a, v.defer_none));
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query_planner::fast::{PlannerSchemas, PlanningInput};
    use crate::query_planner::planner::doc::Parsed;

    const SDL: &str = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { amount: Float label: String node: Node }
type Node @join__type(graph: A) { id: ID next: Node }
"#;

    // inlining a fragment nests the printed request deeper than a client may write, it still
    // gets priced (was 0, so enforcement let it through)
    #[test]
    fn deep_printed_request_is_priced() {
        let nexts = |n| "next { ".repeat(n);
        let closes = |n| "} ".repeat(n);
        let query = format!(
            "{{ amount label node {{ {}...Tail {}}} }} fragment Tail on Node {{ {}id {}}}",
            nexts(28),
            closes(28),
            nexts(28),
            closes(28)
        );
        let parsed = Parsed::new(query.into()).unwrap();
        let fast = PlannerSchemas::new(SDL).unwrap();
        let input = PlanningInput {
            parsed: &parsed,
            name: None,
            labels: 0,
            rejected: &[],
            reuse: false,
            defer: false,
        };
        let program = fast.program(&input, None, |_| usize::MAX, None).unwrap();
        let state = SupergraphState::new(&crate::sdl::parse(SDL).unwrap());
        let config: DemandControlConfig = sonic_rs::from_str(
            r#"{"enabled":true,"operation_cost":{"max":10,"mode":"enforce"},"subgraphs_budget":{"mode":"enforce"}}"#,
        )
        .unwrap();
        let runtime =
            DemandControlRuntime::from_config(Some(&config), Arc::new(Metrics::new(None))).unwrap();
        let plan = runtime.compile_program(&program, parsed.doc(), None, "Query", &state);
        let variables = CoerceVariablesPayload {
            variables_map: None,
        };
        let cost = evaluate_formula_plan(&plan, &state, &variables).unwrap();
        // node and 56 nexts, one each
        assert_eq!(cost.estimated_cost, 57);
    }

    /// The estimated cost of `query` on `sdl` for each of `variables`
    fn estimates(sdl: &str, query: &str, variables: &[String]) -> Vec<u64> {
        let parsed = Parsed::new(query.to_string().into()).unwrap();
        let fast = PlannerSchemas::new(sdl).unwrap();
        let input = PlanningInput {
            parsed: &parsed,
            name: None,
            labels: 0,
            rejected: &[],
            reuse: false,
            defer: false,
        };
        let program = fast.program(&input, None, |_| usize::MAX, None).unwrap();
        let state = SupergraphState::new(&crate::sdl::parse(sdl).unwrap());
        let config: DemandControlConfig = sonic_rs::from_str(
            r#"{"enabled":true,"operation_cost":{"max":1000,"mode":"enforce"},"subgraphs_budget":{"mode":"enforce"}}"#,
        )
        .unwrap();
        let runtime =
            DemandControlRuntime::from_config(Some(&config), Arc::new(Metrics::new(None))).unwrap();
        let plan = runtime.compile_program(&program, parsed.doc(), None, "Mutation", &state);
        variables
            .iter()
            .map(|v| {
                let variables = CoerceVariablesPayload {
                    variables_map: Some(sonic_rs::from_str(v).unwrap()),
                };
                evaluate_formula_plan(&plan, &state, &variables)
                    .unwrap()
                    .estimated_cost
            })
            .collect()
    }

    const COST_SDL: &str = r#"
schema { query: Query mutation: Mutation }
enum join__Graph { A @join__graph(name: "a", url: "") B @join__graph(name: "b", url: "") }
type Query @join__type(graph: A) @join__type(graph: B) {
  me: User @join__field(graph: A)
  users: [User] @join__field(graph: A)
  search(first: Int): [Post] @join__field(graph: B) @listSize(slicingArguments: ["first"])
}
type Mutation @join__type(graph: A) @join__type(graph: B) {
  bump: Int @join__field(graph: B)
  touch: User @join__field(graph: A)
}
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  name: String @join__field(graph: A)
  org: Org @join__field(graph: A)
  label: String @join__field(graph: A, requires: "org { size }")
  posts: [Post] @join__field(graph: B) @listSize(assumedSize: 3)
  score: Int @join__field(graph: B) @cost(weight: 5)
}
type Org @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  name: String @join__field(graph: A)
  size: Int @join__field(graph: B) @join__field(graph: A, external: true)
}
type Post @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  title: String @join__field(graph: B)
  author: User @join__field(graph: B)
}
"#;

    /// A field written twice is one response field, its sub-selections merged: it costs once,
    /// however the copies are spread over fragments
    #[test]
    fn field_written_twice_costs_once() {
        let estimate = |query: &str| estimates(COST_SDL, query, &["{}".to_string()])[0];
        assert_eq!(estimate("{ users { posts { title id } } }"), 4);
        for query in [
            "{ users { posts { title } posts { id } } }",
            "{ users { ...A ...B } } fragment A on User { posts { title } } fragment B on User { posts { id } }",
            "{ users { posts { title } ... on User { posts { id } } } }",
        ] {
            assert_eq!(estimate(query), 4, "{query}");
        }
        for query in [
            "{ me { posts { title } ... on User { posts { id } } } }",
            "{ a: me { posts { title } } a: me { posts { id } } }",
        ] {
            assert_eq!(estimate(query), 5, "{query}");
        }
        assert_eq!(
            estimate(
                "{ search(first: 10) { ...P1 ...P2 } } fragment P1 on Post { author { id } } fragment P2 on Post { author { name } }"
            ),
            21
        );
        assert_eq!(
            estimate("mutation { touch { posts { title } } touch { posts { id } } }"),
            15
        );
        // copies under different conditions stay apart, each counted when it's on
        let costs = estimates(
            COST_SDL,
            "query($a: Boolean!) { users { posts { title } ... @include(if: $a) { posts { id } } } }",
            &[r#"{"a":false}"#.to_string(), r#"{"a":true}"#.to_string()],
        );
        assert_eq!(costs, [4, 7]);
    }

    /// When the whole operation is skipped nothing goes out, the fetch for a `@requires` field's
    /// required data included: it costs nothing
    #[test]
    fn skipped_root_costs_nothing_with_requires() {
        let costs = estimates(
            COST_SDL,
            "query($v: Boolean!) { users @include(if: $v) { label } }",
            &[r#"{"v":false}"#.to_string(), r#"{"v":true}"#.to_string()],
        );
        assert_eq!(costs, [0, 2]);
    }

    /// A request's text can guard a fragment with the router's own variable, which the client
    /// never sends: the actual cost reads it the way the run does, from the client's variables
    #[test]
    fn subgraph_actual_cost_reads_router_variables() {
        let query = "mutation($a: Boolean!) { touch @include(if: $a) { posts { title } score } bump touch { posts { id } score } }";
        let parsed = Parsed::new(query.to_string().into()).unwrap();
        let fast = PlannerSchemas::new(COST_SDL).unwrap();
        let input = PlanningInput {
            parsed: &parsed,
            name: None,
            labels: 0,
            rejected: &[],
            reuse: false,
            defer: false,
        };
        let program = fast.program(&input, None, |_| usize::MAX, None).unwrap();
        let state = SupergraphState::new(&crate::sdl::parse(COST_SDL).unwrap());
        let config: DemandControlConfig = sonic_rs::from_str(
            r#"{"enabled":true,"actual_cost_mode":"by_subgraph","operation_cost":{"max":1000,"mode":"enforce"},"subgraphs_budget":{"mode":"enforce"}}"#,
        )
        .unwrap();
        let runtime =
            DemandControlRuntime::from_config(Some(&config), Arc::new(Metrics::new(None))).unwrap();
        let plan = runtime.compile_program(&program, parsed.doc(), None, "Mutation", &state);
        let CompiledActualCostPlan::BySubgraph(plans) = plan.actual_cost_plan.as_ref() else {
            panic!("expected costs by subgraph");
        };
        // the entities of the unconditional `touch`, on unless the conditional one ran
        let (index, _) = program
            .requests
            .iter()
            .enumerate()
            .find(|(_, r)| body_query(&r.body_prefix).is_some_and(|(_, t)| t.contains("$__none_0")))
            .expect("an entity request guarded by a router variable");
        let json: sonic_rs::Value = sonic_rs::from_str(
            r#"{"_entities":[{"__typename":"User","posts":[{"id":"1"},{"id":"2"}],"score":1}]}"#,
        )
        .unwrap();
        let variables = Some(sonic_rs::from_str(r#"{"a":false}"#).unwrap());
        let cost = crate::executor::execution::demand_control::estimate_actual_subgraph_response_cost_with_compiled_plan(
            &plans[&(index as u64)],
            &crate::executor::response::value::Value::from(json.as_ref()),
            &variables,
            &state,
        );
        // the user, its 2 posts and its score
        assert_eq!(cost, 1 + 2 + 5);
    }

    const MUTATION_SDL: &str = r#"
schema { query: Query mutation: Mutation }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { x: Int }
type Mutation @join__type(graph: A) { m: Int }
"#;

    fn repeated_mutation(n: usize) -> String {
        let vars: String = (0..n)
            .map(|k| format!("$a{k}: Boolean! $b{k}: Boolean! "))
            .collect();
        let fields: String = (0..n)
            .map(|k| format!("m @include(if: $a{k}) @skip(if: $b{k}) "))
            .collect();
        format!("mutation({vars}) {{ {fields} }}")
    }

    // each copy of a conditional mutation field is guarded by "none of the earlier ones ran":
    // those guards stay one name each, they used to double the condition groups per copy
    #[test]
    fn repeated_conditional_mutation_stays_linear() {
        let started = std::time::Instant::now();
        let n = 26;
        let all_off: String = (0..n)
            .map(|k| format!("\"a{k}\":false,\"b{k}\":false,"))
            .collect();
        let costs = estimates(
            MUTATION_SDL,
            &repeated_mutation(n),
            &[format!("{{{}}}", all_off.trim_end_matches(','))],
        );
        assert_eq!(costs, [0]);
        assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());

        // and still exact: it costs when any copy runs, nothing otherwise
        let n = 3;
        let assignments: Vec<u32> = (0..1 << (2 * n)).collect();
        let variables: Vec<String> = assignments
            .iter()
            .map(|bits| {
                let flags: Vec<String> = (0..2 * n)
                    .map(|i| {
                        let name = format!("{}{}", if i % 2 == 0 { 'a' } else { 'b' }, i / 2);
                        format!("\"{name}\":{}", bits >> i & 1 == 1)
                    })
                    .collect();
                format!("{{{}}}", flags.join(","))
            })
            .collect();
        let costs = estimates(MUTATION_SDL, &repeated_mutation(n), &variables);
        let runs =
            |bits: u32| (0..n).any(|k| bits >> (2 * k) & 1 == 1 && bits >> (2 * k + 1) & 1 == 0);
        let one = costs[1];
        assert!(one > 0);
        for (bits, cost) in assignments.iter().zip(costs) {
            let expected = if runs(*bits) { one } else { 0 };
            assert_eq!(cost, expected, "{bits:b}");
        }
    }
}
