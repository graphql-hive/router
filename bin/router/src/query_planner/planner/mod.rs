//! The planner: plans an operation straight from its text (`plan`), and the plans as the router
//! shows them (`plan_nodes`), made from it by `super::planning`.

use std::collections::HashMap;

pub mod check;
pub mod cond;
pub mod display;
pub use graphql_tools::doc;
pub mod error;
pub mod extract;
pub use graphql_tools::lex;
pub mod op;
pub mod plan;
pub mod plan_nodes;
pub mod print;
pub mod schema;
#[cfg(test)]
mod tests;
pub(crate) mod text;

pub static QUERY_PLAN_KIND: &str = "QueryPlan";

#[derive(Debug, Clone)]
pub struct QueryPlannerOptions {
    /// Whether to turn hard-coded argument values into variables.
    /// It's done during normalization, not by the planner.
    pub arguments_to_variables: bool,
    /// Find where entity fetches could copy entities already in the response, see
    /// `traffic_shaping.entity_reuse`. Off, plans have nothing to copy and
    /// planning skips that work.
    pub entity_reuse: bool,
    /// Accept `@defer` in operations and plan deferred fragments separately.
    /// Off by default.
    pub defer: bool,
    /// Plans can be shown to clients, `query_planner.allow_expose`. Only then is the text a
    /// deferred plan shows built and kept.
    pub allow_expose: bool,
    /// The most aliased `_entities` fields one entity request to a subgraph may carry.
    /// `None` means no limit: batches are never split, and all groups of contextual argument
    /// values go in one request.
    ///
    /// Values in `subgraph_max_aliases_per_request` take precedence for their subgraph.
    pub max_aliases_per_request: Option<usize>,
    /// Per-subgraph overrides of `max_aliases_per_request`, keyed by subgraph name.
    pub subgraph_max_aliases_per_request: HashMap<String, usize>,
    /// Subgraph requests ask for matching object type fragments through an interface the
    /// types make up, see `print`'s `fold`
    pub experimental_abstract_type_folding: bool,
}

impl Default for QueryPlannerOptions {
    fn default() -> Self {
        Self {
            arguments_to_variables: true,
            entity_reuse: false,
            defer: false,
            allow_expose: false,
            max_aliases_per_request: None,
            subgraph_max_aliases_per_request: HashMap::new(),
            experimental_abstract_type_folding: false,
        }
    }
}

impl QueryPlannerOptions {
    /// Returns the alias limit for the given subgraph, never less than 1. `usize::MAX` when
    /// unlimited.
    pub fn max_aliases_per_request(&self, subgraph_name: &str) -> usize {
        self.subgraph_max_aliases_per_request
            .get(subgraph_name)
            .copied()
            .or(self.max_aliases_per_request)
            .map_or(usize::MAX, |max| max.max(1))
    }
}
