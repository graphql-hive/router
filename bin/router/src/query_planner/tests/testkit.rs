use std::collections::HashSet;
use std::error::Error;
use std::path::PathBuf;

use graphql_tools::parser::query as query_ast;

use crate::pipeline::progressive_override::RequestOverrideContext;
use crate::query_planner::fast::FastSchema;
use crate::query_planner::state::supergraph_state::SupergraphState;

/// Fixed scale for override percentages: 100% is this much
const PERCENTAGE_SCALE: f64 = 100_000_000.0;

/// Nothing to set up anymore, kept so the tests read as before
pub fn init_logger() {}

pub fn read_supergraph(fixture_path: &str) -> String {
    let supergraph_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(fixture_path);

    std::fs::read_to_string(supergraph_path).expect("Unable to read input file")
}

/// Kept for the whole test run, like the text it reads
pub fn read_supergraph_state(fixture_path: &str) -> SupergraphState<'static> {
    let text = read_supergraph(fixture_path).leak();
    SupergraphState::new(&crate::sdl::parse(text).unwrap())
}

/// Which progressive override labels are on for the request
pub struct PlannerOverrideContext(RequestOverrideContext);

impl Default for PlannerOverrideContext {
    fn default() -> Self {
        Self::from_percentage(0.0)
    }
}

impl PlannerOverrideContext {
    pub fn from_percentage(value: f64) -> Self {
        Self(RequestOverrideContext {
            active_flags: HashSet::new(),
            percentage_value: (value * PERCENTAGE_SCALE) as u64,
        })
    }

    pub fn from_flag(value: String) -> Self {
        Self(RequestOverrideContext {
            active_flags: HashSet::from([value]),
            percentage_value: 0,
        })
    }
}

/// Only `experimental_abstract_type_folding` changes the plan: entity reuse is the executor's
/// job, `merge_across_waves` was a knob of the old planner. Kept so the tests read as before.
#[derive(Default)]
#[allow(dead_code)]
pub struct QueryPlannerOptions {
    pub entity_reuse: bool,
    pub merge_across_waves: bool,
    pub experimental_abstract_type_folding: bool,
}

/// The fast planner's plan, as text (see `crate::query_planner::planner::display`)
#[derive(Debug)]
pub struct QueryPlan(String);

impl std::fmt::Display for QueryPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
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
    let fast = FastSchema::new(supergraph_sdl)?
        .with_abstract_type_folding(options.experimental_abstract_type_folding);
    let labels = fast.labels_on(&override_context.0);
    Ok(QueryPlan(fast.render(&query.to_string(), labels)?))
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

/// `@defer` plans read the same as any other: the fast plan's text shows each deferred part
pub fn build_defer_display_plan(
    fixture_path: &str,
    query: query_ast::Document<'static, String>,
) -> Result<QueryPlan, Box<dyn Error>> {
    build_query_plan_with_defaults(fixture_path, query)
}
