use std::collections::BTreeMap;
use std::sync::Arc;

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
use crate::fast_exec::program::{Request, RequestKind, When};
use crate::fast_exec::Program;
use crate::query_planner::ast::document::Document;
use crate::query_planner::ast::operation::OperationDefinition;
use crate::query_planner::ast::selection_set::SelectionSet;
use crate::query_planner::planner::doc::Doc;
use crate::query_planner::planner::plan_nodes::ConditionGroup;
use crate::query_planner::state::supergraph_state::SupergraphState;
use crate::query_planner::utils::parsing::safe_parse_operation;
use crate::telemetry::logging::targets;
use crate::telemetry::metrics::demand_control_metrics::DemandControlResultCode;
use crate::telemetry::metrics::Metrics;
use crate::telemetry::traces::spans::graphql::GraphQLSpanOperationIdentity;
use ahash::{HashMap as AHashMap, HashMapExt};
use graphql_tools::parser::query::Definition;
use http::{HeaderName, HeaderValue};
use tracing::{debug, info, warn};

use crate::pipeline::error::{ClientPipelineError, PipelineError};

use super::formula::{
    compile_cost_expr_for_operation, evaluate_formula_plan, CostExpr, DemandControlFormulaPlan,
    FormulaFetchNode, FormulaPlanNode,
};

pub struct DemandControlRuntime {
    config: DemandControlConfig,
    expose_headers_flags: Arc<DemandControlExposeHeadersConfig>,
    metrics: Arc<Metrics>,
}

impl DemandControlRuntime {
    /// The actual cost is counted along the operation's fields, read off its parse.
    pub(crate) fn reads_operation(&self) -> bool {
        self.config.actual_cost_mode != DemandControlActualCostMode::BySubgraph
    }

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
            &supergraph.supergraph_state,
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
                supergraph: supergraph.supergraph_state.clone(),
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
        program: &Program,
        doc: Option<&Doc>,
        operation_name: Option<&str>,
        root_type_name: &str,
        supergraph_state: &SupergraphState,
    ) -> DemandControlFormulaPlan {
        let by_subgraph = self.config.actual_cost_mode == DemandControlActualCostMode::BySubgraph;
        let mut actual_by_request = AHashMap::new();
        let mut nodes = Vec::with_capacity(program.requests.len());
        for (i, request) in program.requests.iter().enumerate() {
            let Some(document) = request_document(&request.head) else {
                continue;
            };
            if by_subgraph {
                actual_by_request.insert(
                    i as u64,
                    compile_actual_subgraph_cost_plan(&document, supergraph_state),
                );
            }
            nodes.push(FormulaPlanNode::Fetch(FormulaFetchNode {
                service_name: request.sg_name.to_string(),
                estimated_expr: self.request_cost(program, request, &document, supergraph_state),
            }));
        }

        let actual_cost_plan = if by_subgraph {
            CompiledActualCostPlan::BySubgraph(actual_by_request)
        } else {
            CompiledActualCostPlan::ByResponseShape(
                compile_actual_response_shape_cost_plan_from_doc(
                    doc.expect("a parse when the actual cost reads the operation"),
                    operation_name,
                    root_type_name,
                    supergraph_state,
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
        program: &Program,
        request: &Request,
        document: &Document,
        supergraph_state: &SupergraphState,
    ) -> CostExpr {
        let operation_kind = document.operation.operation_kind.as_ref();
        let root_type = supergraph_state.expect_root_type_name(operation_kind);
        let default_list_size = self.default_list_size_for_subgraph(&request.sg_name);
        let cost = |operation: &OperationDefinition| {
            compile_cost_expr_for_operation(
                operation,
                &document.fragments,
                root_type,
                operation_kind,
                supergraph_state,
                default_list_size,
            )
        };
        let items = &document.operation.selection_set.items;
        // an alias that's off costs nothing, so each one is costed on its own. The text has
        // the aliases in order, one `_entities` field each
        if let RequestKind::Entities(aliases) = &request.kind {
            if aliases.iter().any(|a| a.when.is_some()) && aliases.len() == items.len() {
                let costs = items.iter().zip(aliases.iter()).map(|(item, alias)| {
                    let operation = OperationDefinition {
                        selection_set: SelectionSet {
                            items: vec![item.clone()],
                        },
                        ..document.operation.clone()
                    };
                    when_cost(program, &alias.when, cost(&operation))
                });
                return CostExpr::Add(costs.collect());
            }
        }
        when_cost(program, &request.when, cost(&document.operation))
    }
}

/// The request's operation, read back from its `{"query":"…","variables":{` head
fn request_document(head: &[u8]) -> Option<Document> {
    let (_, text) = body_query(head)?;
    let parsed = safe_parse_operation(&text).ok()?;
    let mut operation = None;
    let mut fragments = Vec::new();
    for definition in parsed.definitions {
        match definition {
            Definition::Operation(op) if operation.is_none() => operation = Some(op.into()),
            Definition::Operation(_) => {}
            Definition::Fragment(fragment) => fragments.push(fragment.into()),
        }
    }
    Some(Document {
        operation: operation?,
        fragments,
    })
}

/// `expr` only when one of the program's conditions in `when` holds
fn when_cost(program: &Program, when: &When, expr: CostExpr) -> CostExpr {
    let Some(ids) = when else {
        return expr;
    };
    let groups = ids
        .iter()
        .filter_map(|&id| {
            let (mut include_if, mut skip_if) = (Vec::new(), Vec::new());
            for &(var, wanted) in program.conds[id as usize].iter() {
                let name = program.vars[var as usize].name.to_string();
                if wanted {
                    include_if.push(name);
                } else {
                    skip_if.push(name);
                }
            }
            ConditionGroup::new(include_if, skip_if)
        })
        .collect();
    CostExpr::AnyOf {
        groups,
        expr: Box::new(expr),
    }
}
