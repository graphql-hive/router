use std::env;
use std::error::Error;
use std::path::PathBuf;
use std::sync::Once;

use lazy_static::lazy_static;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

use graphql_tools::parser::query as query_ast;

use crate::query_planner::ast::defer::{has_defer, prepare_for_planning, DeferredOperation};
use crate::query_planner::ast::normalization::normalize_operation;
use crate::query_planner::graph::edge::PlannerOverrideContext;
use crate::query_planner::planner::plan_nodes::defer::defer_display_plan;
use crate::query_planner::planner::plan_nodes::planning::QueryPlan;
use crate::query_planner::planner::{Planner, QueryPlannerOptions};
use crate::query_planner::state::supergraph_state::SupergraphState;
use crate::query_planner::utils::cancellation::CancellationToken;
use crate::query_planner::utils::parsing::parse_schema;

fn init_test_logger_internal() {
    let tree_layer = tracing_tree::HierarchicalLayer::new(2)
        .with_bracketed_fields(true)
        .with_deferred_spans(false)
        .with_wraparound(25)
        .with_indent_lines(true)
        .with_timer(tracing_tree::time::Uptime::default())
        .with_thread_names(false)
        .with_thread_ids(false)
        .with_targets(false);

    tracing_subscriber::registry()
        .with(tree_layer)
        .with(EnvFilter::from_default_env())
        .init();
}

lazy_static! {
    static ref TRACING_INIT: Once = Once::new();
}

pub fn init_logger() {
    TRACING_INIT.call_once(|| {
        init_test_logger_internal();
    });
}

pub fn read_supergraph(fixture_path: &str) -> String {
    let supergraph_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(fixture_path);

    std::fs::read_to_string(supergraph_path).expect("Unable to read input file")
}

pub fn read_supergraph_state(fixture_path: &str) -> SupergraphState {
    SupergraphState::new(&parse_schema(&read_supergraph(fixture_path)))
}

pub fn build_query_plan(
    fixture_path: &str,
    query: query_ast::Document<'static, String>,
    override_context: PlannerOverrideContext,
    options: QueryPlannerOptions,
) -> Result<QueryPlan, Box<dyn Error>> {
    build_query_plan_from_sdl(
        &read_supergraph(fixture_path),
        query,
        override_context,
        options,
    )
}

pub fn build_query_plan_from_sdl(
    supergraph_sdl: &str,
    query: query_ast::Document<'static, String>,
    override_context: PlannerOverrideContext,
    options: QueryPlannerOptions,
) -> Result<QueryPlan, Box<dyn Error>> {
    Ok(plan_with_defer(supergraph_sdl, query, override_context, options)?.0)
}

/// Plans an operation using the connector book compiled by the planner.
pub fn build_query_plan_with_connector_book(
    fixture_path: &str,
    query: query_ast::Document<'static, String>,
    override_context: PlannerOverrideContext,
) -> Result<QueryPlan, Box<dyn Error>> {
    build_query_plan(
        fixture_path,
        query,
        override_context,
        QueryPlannerOptions::default(),
    )
}

/// The plan of an operation with `@defer` as it's shown when exposed, with `Defer` nodes.
pub fn build_defer_display_plan(
    fixture_path: &str,
    query: query_ast::Document<'static, String>,
) -> Result<crate::query_planner::planner::plan_nodes::QueryPlan, Box<dyn Error>> {
    let (plan, deferred) = plan_with_defer(
        &read_supergraph(fixture_path),
        query,
        PlannerOverrideContext::default(),
        Default::default(),
    )?;
    let deferred = deferred.ok_or("the operation has no @defer")?;
    let supergraph = read_supergraph_state(fixture_path);
    Ok(defer_display_plan(
        &plan.into_executable(&supergraph),
        &deferred.layout,
    ))
}

/// Plans like the router does, `@defer` included.
pub fn plan_with_defer(
    supergraph_sdl: &str,
    query: query_ast::Document<'static, String>,
    override_context: PlannerOverrideContext,
    options: QueryPlannerOptions,
) -> Result<(QueryPlan, Option<DeferredOperation>), Box<dyn Error>> {
    // the router's own way to plan, fragment groups included
    let planner = Planner::new_from_supergraph(&parse_schema(supergraph_sdl), options)?;
    let document = normalize_operation(planner.supergraph(), &query, None)?;
    let deferred = has_defer(&document.executable_operation().selection_set)
        .then(|| prepare_for_planning(document.executable_operation(), planner.supergraph(), true));
    let operation = deferred
        .as_ref()
        .map_or(document.executable_operation(), |d| &d.operation);
    let plan = planner.plan_from_normalized_operation(
        operation,
        &override_context,
        &CancellationToken::new(),
    )?;
    // the router schedules the fetches with the parts they're for, see `with_defer_parts`
    let plan = match deferred.as_ref().filter(|d| !d.layout.parts.is_empty()) {
        Some(deferred) => plan.with_defer_parts(&deferred.layout.parts)?,
        None => plan,
    };

    Ok((plan, deferred))
}

pub fn build_query_plan_with_defaults(
    fixture_path: &str,
    query: query_ast::Document<'static, String>,
) -> Result<QueryPlan, Box<dyn Error>> {
    build_query_plan(
        fixture_path,
        query,
        PlannerOverrideContext::default(),
        Default::default(),
    )
}
