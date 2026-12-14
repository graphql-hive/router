use std::collections::BTreeMap;
use std::sync::Arc;

use crate::config::demand_control::{
    DemandControlActualCostMode, DemandControlConfig, DemandControlExposeHeadersConfig,
    DemandControlMode,
};
use crate::executor::execution::demand_control::{
    compile_actual_response_shape_cost_plan, compile_actual_subgraph_cost_plan,
    CompiledActualCostPlan, CompiledSubgraphActualCostPlan, DemandControlEvaluation,
    DemandControlExecutionActualCostContext, DemandControlExecutionContext,
    DemandControlExecutionOperationContext, DemandControlExecutionSubgraphsContext,
};
use crate::executor::execution::plan::CoerceVariablesPayload;
use crate::executor::hooks::on_supergraph_load::SupergraphSnapshot;
use crate::query_planner::ast::operation::{OperationDefinition, PlanningFetchOperation};
use crate::query_planner::ast::{selection_item::SelectionItem, selection_set::SelectionSet};
use crate::query_planner::planner::plan_nodes::{
    EntityBatchAlias, FetchNode, PathSegment, PlanNode, Planning, QueryPlan, ResponsePathRef,
};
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
    compile_cost_expr_for_operation, compile_entity_count, evaluate_formula_plan, CostExpr,
    DemandControlFormulaPlan, FormulaFetchNode, FormulaPlanNode, ResponseSource,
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
            supergraph.planner.supergraph(),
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
                supergraph: supergraph.planner.supergraph().clone(),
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

    #[doc(hidden)]
    pub fn compile_plan(
        &self,
        query_plan: &QueryPlan<Planning>,
        operation_for_plan: &OperationDefinition,
        root_type_name: &str,
        supergraph_state: &SupergraphState,
    ) -> DemandControlFormulaPlan {
        let mut actual_plans_by_fetch_hash =
            if self.config.actual_cost_mode == DemandControlActualCostMode::BySubgraph {
                Some(AHashMap::new())
            } else {
                None
            };

        // every fetch of the plan first: an entity fetch is sized by the fetches above it
        let mut sources = Vec::new();
        if let Some(node) = query_plan.node() {
            self.collect_response_sources(node, None, supergraph_state, &mut sources);
        }

        let root = query_plan
            .node()
            .map(|node| {
                self.compile_formula_plan_node(
                    node,
                    None,
                    &sources,
                    supergraph_state,
                    &mut actual_plans_by_fetch_hash,
                )
            })
            .unwrap_or(FormulaPlanNode::Aggregate(vec![]));

        let actual_cost_plan =
            if self.config.actual_cost_mode == DemandControlActualCostMode::BySubgraph {
                CompiledActualCostPlan::BySubgraph(
                    // Safe to unwrap because we set this up as Some if the mode is WithCompiledPlan
                    actual_plans_by_fetch_hash.unwrap(),
                )
            } else {
                CompiledActualCostPlan::ByResponseShape(compile_actual_response_shape_cost_plan(
                    operation_for_plan,
                    root_type_name,
                    supergraph_state,
                    &self.config.default_costs,
                    self.config.abstract_types,
                ))
            };

        DemandControlFormulaPlan {
            root,
            actual_cost_plan: Arc::new(actual_cost_plan),
            input_object_cost: self.config.default_costs.input_object,
        }
    }

    /// Lists what every fetch under `node` selects, with the response path it writes that
    /// under: `flatten_path` for a fetch in a `Flatten`, the paths of the alias for the
    /// aliases of a batch, the root otherwise.
    fn collect_response_sources<'plan>(
        &self,
        node: &'plan PlanNode<Planning>,
        flatten_path: Option<ResponsePathRef<'plan>>,
        supergraph_state: &'plan SupergraphState,
        sources: &mut Vec<ResponseSource<'plan>>,
    ) {
        let mut child = |node: &'plan PlanNode<Planning>| {
            self.collect_response_sources(node, flatten_path, supergraph_state, sources)
        };
        match node {
            PlanNode::Fetch(fetch) => sources.push(self.fetch_source(
                fetch,
                flatten_path.map(response_keys).unwrap_or_default(),
                supergraph_state,
            )),
            PlanNode::BatchFetch(fetch) => {
                let document = fetch.operation.document.as_ref();
                let root_type_name =
                    supergraph_state.expect_root_type_name(fetch.operation_kind.as_ref());
                let default_list_size = self.default_list_size_for_subgraph(&fetch.service_name);
                for item in &document.operation.selection_set.items {
                    let Some(alias) = batch_alias_of(item, &fetch.entity_batch.aliases) else {
                        continue;
                    };
                    for path in alias.merge_paths.iter() {
                        sources.push(ResponseSource {
                            path: response_keys(path),
                            selections: std::slice::from_ref(item),
                            fragments: &document.fragments,
                            root_type_name,
                            output_rewrites: alias.output_rewrites.as_deref().unwrap_or_default(),
                            default_list_size,
                        });
                    }
                }
            }
            PlanNode::Subscription(subscription) => {
                sources.push(self.fetch_source(&subscription.primary, Vec::new(), supergraph_state))
            }
            PlanNode::Flatten(flatten) => self.collect_response_sources(
                &flatten.node,
                Some(flatten.path.as_ref()),
                supergraph_state,
                sources,
            ),
            PlanNode::Sequence(sequence) => sequence.nodes.iter().for_each(&mut child),
            PlanNode::Parallel(parallel) => parallel.nodes.iter().for_each(&mut child),
            PlanNode::Defer(defer) => defer
                .primary
                .node
                .as_deref()
                .into_iter()
                .chain(
                    defer
                        .deferred
                        .iter()
                        .filter_map(|node| node.node.as_deref()),
                )
                .for_each(&mut child),
        }
    }

    /// What `fetch` selects, written under `path`.
    fn fetch_source<'plan>(
        &self,
        fetch: &'plan FetchNode<Planning>,
        path: Vec<&'plan str>,
        supergraph_state: &'plan SupergraphState,
    ) -> ResponseSource<'plan> {
        let document = fetch.operation.document.as_ref();
        ResponseSource {
            path,
            selections: &document.operation.selection_set.items,
            fragments: &document.fragments,
            root_type_name: supergraph_state.expect_root_type_name(fetch.operation_kind.as_ref()),
            output_rewrites: fetch.output_rewrites.as_deref().unwrap_or_default(),
            default_list_size: self.default_list_size_for_subgraph(&fetch.service_name),
        }
    }

    fn compile_actual_cost_plan(
        &self,
        operation: &PlanningFetchOperation,
        supergraph_state: &SupergraphState,
        actual_plans_by_fetch_hash: &mut Option<AHashMap<u64, CompiledSubgraphActualCostPlan>>,
    ) {
        if let Some(actual_plans_by_fetch_hash) = actual_plans_by_fetch_hash {
            actual_plans_by_fetch_hash
                .entry(operation.operation.hash)
                .or_insert_with(|| {
                    compile_actual_subgraph_cost_plan(
                        operation.document.as_ref(),
                        supergraph_state,
                        &self.config.default_costs,
                        self.config.abstract_types,
                    )
                });
        }
    }

    fn compile_formula_fetch_node(
        &self,
        service_name: &str,
        operation_kind: Option<&OperationKind>,
        operation: &PlanningFetchOperation,
        supergraph_state: &SupergraphState,
        actual_plans_by_fetch_hash: &mut Option<AHashMap<u64, CompiledSubgraphActualCostPlan>>,
        entity_count: Option<&CostExpr>,
    ) -> FormulaFetchNode {
        let default_list_size = self.default_list_size_for_subgraph(service_name);
        let root_type = supergraph_state.expect_root_type_name(operation_kind);
        let document = operation.document.as_ref();
        self.compile_actual_cost_plan(operation, supergraph_state, actual_plans_by_fetch_hash);
        FormulaFetchNode {
            service_name: service_name.to_string(),
            estimated_expr: compile_cost_expr_for_operation(
                &document.operation,
                &document.fragments,
                root_type,
                operation_kind,
                supergraph_state,
                default_list_size,
                &self.config.default_costs,
                self.config.abstract_types,
                entity_count,
            ),
        }
    }

    fn compile_formula_plan_node(
        &self,
        node: &PlanNode<Planning>,
        flatten_path: Option<ResponsePathRef<'_>>,
        sources: &[ResponseSource<'_>],
        supergraph_state: &SupergraphState,
        actual_plans_by_fetch_hash: &mut Option<AHashMap<u64, CompiledSubgraphActualCostPlan>>,
    ) -> FormulaPlanNode {
        let mut child = |node: &PlanNode<Planning>| {
            self.compile_formula_plan_node(
                node,
                flatten_path,
                sources,
                supergraph_state,
                actual_plans_by_fetch_hash,
            )
        };
        match node {
            PlanNode::Fetch(fetch) => {
                // an entity fetch sends one entity for every object at its flatten path
                let entity_count = flatten_path.map(|path| {
                    compile_entity_count(
                        &[response_keys(path)],
                        sources,
                        supergraph_state,
                        self.default_list_size_for_subgraph(&fetch.service_name),
                    )
                });
                let mut fetch_node = self.compile_formula_fetch_node(
                    &fetch.service_name,
                    fetch.operation_kind.as_ref(),
                    &fetch.operation,
                    supergraph_state,
                    actual_plans_by_fetch_hash,
                    entity_count.as_ref(),
                );
                // a fetch that doesn't run costs nothing
                if let Some(groups) = &fetch.run_if {
                    fetch_node.estimated_expr = CostExpr::AnyOf {
                        groups: groups.clone(),
                        expr: Box::new(fetch_node.estimated_expr),
                    };
                }
                FormulaPlanNode::Fetch(fetch_node)
            }
            PlanNode::BatchFetch(fetch) => {
                self.compile_actual_cost_plan(
                    &fetch.operation,
                    supergraph_state,
                    actual_plans_by_fetch_hash,
                );
                // an alias sends the entities of its own paths, and one that's off costs
                // nothing, so each one is costed on its own
                let aliases = &fetch.entity_batch.aliases;
                let document = fetch.operation.document.as_ref();
                let root_type =
                    supergraph_state.expect_root_type_name(fetch.operation_kind.as_ref());
                let default_list_size = self.default_list_size_for_subgraph(&fetch.service_name);
                let costs = document.operation.selection_set.items.iter().map(|item| {
                    let alias = batch_alias_of(item, aliases);
                    let entity_count = alias.map(|alias| {
                        let paths: Vec<_> = alias.merge_paths.iter().map(response_keys).collect();
                        compile_entity_count(&paths, sources, supergraph_state, default_list_size)
                    });
                    let operation = OperationDefinition {
                        name: None,
                        operation_kind: document.operation.operation_kind.clone(),
                        selection_set: SelectionSet {
                            items: vec![item.clone()],
                        },
                        variable_definitions: document.operation.variable_definitions.clone(),
                    };
                    let expr = compile_cost_expr_for_operation(
                        &operation,
                        &document.fragments,
                        root_type,
                        fetch.operation_kind.as_ref(),
                        supergraph_state,
                        default_list_size,
                        &self.config.default_costs,
                        self.config.abstract_types,
                        entity_count.as_ref(),
                    );
                    match alias.and_then(|alias| alias.run_if.clone()) {
                        Some(groups) => CostExpr::AnyOf {
                            groups,
                            expr: Box::new(expr),
                        },
                        None => expr,
                    }
                });
                FormulaPlanNode::Fetch(FormulaFetchNode {
                    service_name: fetch.service_name.clone(),
                    estimated_expr: CostExpr::Add(costs.collect()),
                })
            }
            PlanNode::Subscription(subscription) => {
                let fetch = &subscription.primary;
                FormulaPlanNode::Fetch(self.compile_formula_fetch_node(
                    &fetch.service_name,
                    fetch.operation_kind.as_ref(),
                    &fetch.operation,
                    supergraph_state,
                    actual_plans_by_fetch_hash,
                    None,
                ))
            }
            PlanNode::Flatten(flatten) => self.compile_formula_plan_node(
                &flatten.node,
                Some(flatten.path.as_ref()),
                sources,
                supergraph_state,
                actual_plans_by_fetch_hash,
            ),
            PlanNode::Sequence(sequence) => {
                FormulaPlanNode::Aggregate(sequence.nodes.iter().map(&mut child).collect())
            }
            PlanNode::Parallel(parallel) => {
                FormulaPlanNode::Aggregate(parallel.nodes.iter().map(&mut child).collect())
            }
            PlanNode::Defer(defer) => {
                let primary = defer.primary.node.as_deref().map(&mut child);
                let deferred = defer
                    .deferred
                    .iter()
                    .filter_map(|node| node.node.as_deref())
                    .map(&mut child)
                    .collect::<Vec<_>>();
                FormulaPlanNode::Aggregate(primary.into_iter().chain(deferred).collect())
            }
        }
    }
}

/// The response keys of a flatten path. `@` and type conditions don't name a field, so
/// they're left out: `ships.@.owner` is `ships`, then `owner`.
fn response_keys(path: ResponsePathRef<'_>) -> Vec<&str> {
    path.as_slice()
        .iter()
        .filter_map(|segment| match segment {
            PathSegment::Field(key) => Some(&**key),
            PathSegment::TypeCondition(_) | PathSegment::List => None,
        })
        .collect()
}

/// The alias of a batch that a root field of the batch's operation is for.
fn batch_alias_of<'plan>(
    item: &SelectionItem,
    aliases: &'plan [EntityBatchAlias],
) -> Option<&'plan EntityBatchAlias> {
    match item {
        SelectionItem::Field(field) => aliases
            .iter()
            .find(|alias| field.alias.as_ref() == Some(&alias.alias)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::sync::Arc;

    use graphql_tools::validation::{rules::default_rules_validation_plan, validate::validate};

    use super::DemandControlRuntime;
    use crate::executor::execution::plan::CoerceVariablesPayload;
    use crate::pipeline::demand_control::formula::{
        compile_entity_count, evaluate_formula_plan, ResponseSource,
    };
    use crate::query_planner::{
        ast::normalization::normalize_operation,
        consumer_schema::ConsumerSchema,
        planner::plan_nodes::planning::{PlanNode, QueryPlan},
        state::supergraph_state::SupergraphState,
        tests::testkit::{build_query_plan_with_defaults, read_supergraph, read_supergraph_state},
        utils::parsing::{parse_operation, parse_schema},
    };
    use crate::telemetry::metrics::Metrics;

    /// `accounts`, `products`, `reviews` and `inventory`, with no `@listSize` anywhere.
    const PRODUCTS: &str = "fixture/products-example.supergraph.graphql";
    /// `movies` returns every list, sized in different ways, and `ratings` extends `Movie`.
    const MOVIES: &str = "fixture/tests/demand-control-entity-counts.supergraph.graphql";
    /// `Post.author` requires `comments(limit: 3)`, which the planner fetches under an alias.
    const REQUIRES_ARGUMENTS: &str = "fixture/tests/audit-requires-arguments.supergraph.graphql";

    type Estimate = (u64, BTreeMap<String, u64>);

    /// The estimated cost of `query`, in all and for each subgraph, or why there is none.
    fn try_estimate(
        fixture: &str,
        default_list_size: serde_json::Value,
        query: &str,
        variables: &[(&str, sonic_rs::Value)],
    ) -> Result<Estimate, String> {
        try_estimate_with(fixture, default_list_size, "sum", query, variables)
    }

    /// `try_estimate` with `abstract_types` set to `sum` or `max`.
    fn try_estimate_with(
        fixture: &str,
        default_list_size: serde_json::Value,
        abstract_types: &str,
        query: &str,
        variables: &[(&str, sonic_rs::Value)],
    ) -> Result<Estimate, String> {
        let supergraph = read_supergraph_state(fixture);
        let config = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "operation_cost": { "max": 1_000_000, "mode": "measure" },
            "subgraphs_budget": { "mode": "measure" },
            "default_list_size": default_list_size,
            "abstract_types": abstract_types,
        }))
        .expect("a demand control config");
        let runtime =
            DemandControlRuntime::from_config(Some(&config), Arc::new(Metrics::new(None)))
                .expect("demand control is on");

        let operation = parse_operation(query);
        let consumer_schema =
            ConsumerSchema::new_from_supergraph(&parse_schema(&read_supergraph(fixture)), true);
        let errors = validate(
            &consumer_schema.document,
            &operation,
            &default_rules_validation_plan(),
        );
        assert!(errors.is_empty(), "the router rejects {query}: {errors:#?}");
        let normalized = normalize_operation(&supergraph, &operation, None).unwrap();
        let query_plan = build_query_plan_with_defaults(fixture, operation).unwrap();
        let formula_plan = runtime.compile_plan(
            &query_plan,
            normalized.executable_operation(),
            "Query",
            &supergraph,
        );

        let variables: HashMap<_, _> = variables
            .iter()
            .map(|(name, value)| (name.to_string(), value.clone()))
            .collect();
        let evaluation = evaluate_formula_plan(
            &formula_plan,
            &supergraph,
            &CoerceVariablesPayload {
                variables_map: Some(variables),
            },
        )
        .map_err(|error| format!("{error:?}"))?;
        Ok((
            evaluation.estimated_cost,
            evaluation.per_subgraph.as_ref().clone(),
        ))
    }

    /// The estimated cost of `query` with a default list size of 10.
    fn estimate(fixture: &str, query: &str) -> Estimate {
        try_estimate(fixture, serde_json::json!({ "all": 10 }), query, &[]).unwrap()
    }

    fn costs(total: u64, per_subgraph: &[(&str, u64)]) -> Estimate {
        let per_subgraph = per_subgraph
            .iter()
            .map(|(subgraph, cost)| (subgraph.to_string(), *cost))
            .collect();
        (total, per_subgraph)
    }

    /// One batch to `reviews` extends `me`, one object, and the ten `topProducts`. Each alias
    /// sends the entities of its own path: 1 × (1 + 10) and 10 × (1 + 10).
    #[test]
    fn batch_aliases_are_sized_by_their_own_paths() {
        assert_eq!(
            estimate(
                PRODUCTS,
                "{ me { reviews { body } } topProducts { reviews { body } } }"
            ),
            costs(132, &[("accounts", 1), ("products", 10), ("reviews", 121)])
        );
    }

    /// `me.reviews.@.product` goes through a list an entity fetch returns: `reviews` extends
    /// `me`, one object, with ten reviews, and `inventory` extends the product of each.
    #[test]
    fn list_of_an_entity_fetch_sizes_the_fetch_below_it() {
        assert_eq!(
            estimate(PRODUCTS, "{ me { reviews { product { inStock } } } }"),
            costs(32, &[("accounts", 1), ("inventory", 10), ("reviews", 21)])
        );
    }

    /// A list is sized by the subgraph that returns it: the three `movies` that `movies`
    /// returns are three entities for `ratings`, whose own default is ten.
    #[test]
    fn list_is_sized_by_the_subgraph_that_returns_it() {
        assert_eq!(
            try_estimate(
                MOVIES,
                serde_json::json!({ "all": 10, "subgraphs": { "movies": 3 } }),
                "{ movies { rating } }",
                &[],
            ),
            Ok(costs(6, &[("movies", 3), ("ratings", 3)]))
        );
    }

    /// The slicing argument of the parent list is read from the request's variables, for the
    /// entity fetch like for the list itself.
    #[test]
    fn slicing_argument_variable_sizes_the_entity_fetch() {
        for n in [3u64, 7] {
            assert_eq!(
                try_estimate(
                    MOVIES,
                    serde_json::json!({ "all": 10 }),
                    "query($n: Int) { recentMovies(first: $n) { rating } }",
                    &[("n", sonic_rs::json!(n))],
                ),
                Ok(costs(2 * n, &[("movies", n), ("ratings", n)]))
            );
        }
    }

    /// A list estimated as empty still leaves the fetch that extends it one entity: with a
    /// slicing argument of zero, with a negative one, and with no default list size.
    #[test]
    fn entity_fetch_is_never_less_than_one_entity() {
        for query in [
            "{ recentMovies(first: 0) { rating } }",
            "{ recentMovies(first: -3) { rating } }",
        ] {
            assert_eq!(
                estimate(MOVIES, query),
                costs(1, &[("movies", 0), ("ratings", 1)]),
                "{query}"
            );
        }
        assert_eq!(
            try_estimate(MOVIES, serde_json::json!({}), "{ movies { rating } }", &[]),
            Ok(costs(1, &[("movies", 0), ("ratings", 1)]))
        );
    }

    /// Paths are response keys, so an aliased list is found under its alias, and a fetch that
    /// extends two lists sends the entities of both: 2 + 4.
    #[test]
    fn aliased_lists_add_up() {
        assert_eq!(
            estimate(
                MOVIES,
                "{ a: recentMovies(first: 2) { rating } b: recentMovies(first: 4) { rating } }"
            ),
            costs(12, &[("movies", 6), ("ratings", 6)])
        );
    }

    /// `moviePage(first:)` sizes its `items` with `sizedFields`, and so the entity fetch at
    /// `moviePage.items.@`: one page and three items, then three entities.
    #[test]
    fn sized_fields_size_the_entity_fetch() {
        assert_eq!(
            estimate(MOVIES, "{ moviePage(first: 3) { items { rating } } }"),
            costs(7, &[("movies", 4), ("ratings", 3)])
        );
    }

    /// `grid` is `[[Movie!]!]!` with an assumed size of four, path `grid.@.@`. The formula
    /// sizes it as one list of four, and the entity fetch counts the same four.
    #[test]
    fn list_of_lists_is_sized_as_one_list() {
        assert_eq!(
            estimate(MOVIES, "{ grid { rating } }"),
            costs(8, &[("movies", 4), ("ratings", 4)])
        );
    }

    /// `movies` selects both `theaters` through one fragment, `...a`, and the paths
    /// `a.@.movies.@` and `b.@.movies.@` go through it: 10 × 10 entities each.
    #[test]
    fn path_goes_through_a_fragment_spread() {
        assert_eq!(
            estimate(
                MOVIES,
                "{ a: theaters { movies { rating } } b: theaters { movies { rating } } }"
            ),
            costs(420, &[("movies", 220), ("ratings", 200)])
        );
    }

    /// `clips` is `[Movie]` on `Short` and `[Movie!]!` on `Documentary`, so the planner asks
    /// for the second one under an alias and renames it back. The path is `features.@.clips.@`
    /// for both, and the larger of the two lists counts: 10 × 10, not the 10 × 2 of `Short`.
    #[test]
    fn key_the_planner_aliased_is_found_under_the_key_of_the_path() {
        assert_eq!(
            estimate(
                MOVIES,
                "{ features { ... on Short { clips { rating } } ... on Documentary { clips { rating } } } }"
            ),
            costs(230, &[("movies", 130), ("ratings", 100)])
        );
    }

    /// `extra` and, below it, `clips` both have a different type in the subgraph for each of
    /// two types, so the planner aliases one `extra` and one `clips` and renames them back.
    /// The rename of `clips` reads `extra` by the client's key. The larger `clips` counts:
    /// 10 features × 3 sections × 9 clips.
    #[test]
    fn keys_the_planner_aliased_one_below_the_other_are_found() {
        let query = "{ features { ... on Short { extra { note } } ... on Documentary { extra { sections { ... on Interview { clips { rating } } ... on Montage { clips { rating } } } } } } }";
        let query_plan = build_query_plan_with_defaults(MOVIES, parse_operation(query)).unwrap();
        assert_eq!(
            format!("{query_plan}")
                .matches("_internal_qp_alias_0:")
                .count(),
            2,
            "expected the planner to alias `extra` and `clips`, got {query_plan}"
        );
        let (_, by_subgraph) = estimate(MOVIES, query);
        assert_eq!(by_subgraph.get("ratings"), Some(&270));
    }

    /// `abstract_types: max` changes what the objects of a union cost, not how many a fetch
    /// extends: `movies` costs the larger of the two `clips`, 10 × (1 + 10), where `sum` adds
    /// both, and `ratings` gets the same 10 × 10 entities.
    #[test]
    fn entity_fetch_is_sized_the_same_under_max() {
        let estimate = |abstract_types: &str| {
            try_estimate_with(
                MOVIES,
                serde_json::json!({ "all": 10 }),
                abstract_types,
                "{ features { ... on Short { clips { rating } } ... on Documentary { clips { rating } } } }",
                &[],
            )
        };
        assert_eq!(
            estimate("sum"),
            Ok(costs(230, &[("movies", 130), ("ratings", 100)]))
        );
        assert_eq!(
            estimate("max"),
            Ok(costs(210, &[("movies", 110), ("ratings", 100)]))
        );
    }

    /// With different arguments the two `clips` get a fetch each, at
    /// `features.@|[Short].clips.@` and `features.@|[Documentary].clips.@`. A type condition
    /// doesn't narrow a count, so each counts the larger list: 10 × 6, twice.
    #[test]
    fn type_condition_in_a_path_does_not_narrow_the_count() {
        assert_eq!(
            estimate(
                MOVIES,
                "{ features { ... on Short { clips { rating } } ... on Documentary { clips(first: 6) { rating } } } }"
            ),
            costs(210, &[("movies", 90), ("ratings", 120)])
        );
    }

    /// The fetch for the `clips` of `Documentary` only runs, and only costs, when they're on.
    /// The one for `Short` reads both lists: its own two when the ten of `Documentary` are
    /// off, the larger ten when they're on.
    #[test]
    fn field_that_is_off_is_not_counted() {
        let estimate = |on: bool| {
            try_estimate(
                MOVIES,
                serde_json::json!({ "all": 10 }),
                "query($on: Boolean!) { features { ... on Short { clips { rating } } ... on Documentary { clips @include(if: $on) { rating } } } }",
                &[("on", sonic_rs::json!(on))],
            )
        };
        assert_eq!(
            estimate(false),
            Ok(costs(50, &[("movies", 30), ("ratings", 20)]))
        );
        assert_eq!(
            estimate(true),
            Ok(costs(330, &[("movies", 130), ("ratings", 200)]))
        );
    }

    /// `comments(limit: 3)` is there for a `@requires` only, under a key of the planner's
    /// that stays in the path, `feed.@._internal_qp_alias_0.@`. The fetch at that path
    /// extends ten comments of each of the ten posts.
    #[test]
    fn key_the_planner_added_is_found_in_the_path() {
        assert_eq!(
            estimate(
                REQUIRES_ARGUMENTS,
                "{ feed { author { id } comments(limit: 1) { id } } }"
            ),
            costs(340, &[("c", 110), ("d", 230)])
        );
    }

    /// The root fetch of a mutation is a place objects come from like any other: 10 for the
    /// mutation and the two movies it returns, then two entities.
    #[test]
    fn mutation_sizes_the_entity_fetch_below_it() {
        assert_eq!(
            estimate(MOVIES, "mutation { addMovies { rating } }"),
            costs(14, &[("movies", 12), ("ratings", 2)])
        );
    }

    /// So is the fetch of a subscription, for the entity fetches that run on each event.
    #[test]
    fn subscription_sizes_the_entity_fetch_below_it() {
        assert_eq!(
            estimate(MOVIES, "subscription { moviesAdded { rating } }"),
            costs(8, &[("movies", 4), ("ratings", 4)])
        );
    }

    /// A deferred entity fetch is sized by the list the primary part returns.
    #[test]
    fn deferred_entity_fetch_is_sized_by_its_path() {
        let query = "{ recentMovies(first: 2) { title ... @defer { rating } } }";
        let query_plan = build_query_plan_with_defaults(MOVIES, parse_operation(query)).unwrap();
        assert!(
            format!("{query_plan:?}").contains("defer: Some("),
            "expected a fetch for the deferred part, got {query_plan}"
        );
        assert_eq!(
            estimate(MOVIES, query),
            costs(4, &[("movies", 2), ("ratings", 2)])
        );
    }

    /// A fetch below a list that's off doesn't run, the planner gave it that condition, so
    /// it costs nothing and its count isn't read. `a` has no slicing argument here, which is
    /// an error to estimate.
    #[test]
    fn fetch_below_a_list_that_is_off_costs_nothing() {
        let query = "query($x: Boolean!) { a: recentMovies @include(if: $x) { rating } b: recentMovies(first: 2) { rating } }";
        let estimate = |x: bool| {
            try_estimate(
                MOVIES,
                serde_json::json!({ "all": 10 }),
                query,
                &[("x", sonic_rs::json!(x))],
            )
        };
        assert_eq!(
            estimate(false),
            Ok(costs(4, &[("movies", 2), ("ratings", 2)]))
        );
        let error = estimate(true).expect_err("no slicing argument");
        assert!(error.contains("CostInvalidSlicingArguments"), "{error}");
    }

    /// The selections of the root fetch of `query_plan`, as a place objects come from, in a
    /// subgraph with that default list size.
    fn root_source<'plan>(
        query_plan: &'plan QueryPlan,
        supergraph: &'plan SupergraphState,
        default_list_size: usize,
    ) -> ResponseSource<'plan> {
        let Some(PlanNode::Fetch(fetch)) = query_plan.node() else {
            panic!("expected a single fetch, got {query_plan}");
        };
        let document = fetch.operation.document.as_ref();
        ResponseSource {
            path: Vec::new(),
            selections: &document.operation.selection_set.items,
            fragments: &document.fragments,
            root_type_name: supergraph.expect_root_type_name(fetch.operation_kind.as_ref()),
            output_rewrites: &[],
            default_list_size,
        }
    }

    /// Two fetches that return the same list fill the same objects. When they size it
    /// differently, here with the default list sizes of two subgraphs, the larger size
    /// counts, whichever fetch comes first in the plan.
    #[test]
    fn fetches_that_size_a_list_differently_give_the_largest_count() {
        let supergraph = read_supergraph_state(MOVIES);
        let query_plan =
            build_query_plan_with_defaults(MOVIES, parse_operation("{ movies { id } }")).unwrap();
        let path = [vec!["movies"]];

        for sizes in [[2, 5], [5, 2]] {
            let sources = sizes.map(|size| root_source(&query_plan, &supergraph, size));
            let count = compile_entity_count(&path, &sources, &supergraph, 0);
            assert_eq!(count.to_string(), "5");
        }
    }

    /// A path no fetch of the plan selects counts the fallback, alone or next to one that has
    /// a count: 10 movies and 7.
    #[test]
    fn path_no_fetch_selects_counts_the_fallback() {
        let supergraph = read_supergraph_state(MOVIES);
        let query_plan =
            build_query_plan_with_defaults(MOVIES, parse_operation("{ movies { id } }")).unwrap();
        let sources = [root_source(&query_plan, &supergraph, 10)];
        let count =
            |paths: &[Vec<&str>]| compile_entity_count(paths, &sources, &supergraph, 7).to_string();

        assert_eq!(count(&[vec!["movies"]]), "10");
        assert_eq!(count(&[vec!["theaters"]]), "7");
        assert_eq!(count(&[vec!["movies"], vec!["movies", "cast"]]), "17");
    }

    /// A field that's off puts no objects at its path, and its size isn't read then.
    #[test]
    fn field_that_is_off_holds_no_objects() {
        let supergraph = read_supergraph_state(MOVIES);
        let query_plan = build_query_plan_with_defaults(
            MOVIES,
            parse_operation("query($on: Boolean!) { movies @include(if: $on) { id } }"),
        )
        .unwrap();
        let sources = [root_source(&query_plan, &supergraph, 10)];

        let count = compile_entity_count(&[vec!["movies"]], &sources, &supergraph, 0);
        assert_eq!(count.to_string(), "max((if $on then 10 else 0), 1)");
    }
}
