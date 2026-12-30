//! Reading what composition wrote in a supergraph: its `@join__*` directives.

use ahash::HashMap as AHashMap;
use graphql_tools::static_graphql::schema::{Directive, Value};

/// `join__Graph` value -> subgraph name: the planner's
/// [`SupergraphState::known_subgraphs`](crate::query_planner::state::supergraph_state::SupergraphState::known_subgraphs).
pub type JoinGraphs = AHashMap<String, String>;

pub fn argument<'a>(directive: &'a Directive, name: &str) -> Option<&'a Value> {
    directive
        .arguments
        .iter()
        .find(|(arg, _)| arg == name)
        .map(|(_, value)| value)
}

/// `(subgraph name, args)` of every `@join__directive` in `directives` with one of `names`,
/// once per subgraph in its `graphs`.
pub fn join_directives<'d>(
    directives: &'d [Directive],
    graphs: &JoinGraphs,
    names: &[&str],
) -> Vec<(String, &'d [(String, Value)])> {
    let mut found = Vec::new();
    for directive in directives.iter().filter(|d| d.name == "join__directive") {
        let named = matches!(
            argument(directive, "name"),
            Some(Value::String(name)) if names.contains(&name.as_str())
        );
        if !named {
            continue;
        }
        let Some(Value::Object(args)) = argument(directive, "args") else {
            continue;
        };
        // composition always writes `graphs` as a list
        let Some(Value::List(items)) = argument(directive, "graphs") else {
            continue;
        };
        for item in items {
            let Value::Enum(id) = item else {
                continue;
            };
            if let Some(subgraph) = graphs.get(id.as_str()) {
                found.push((subgraph.clone(), args.as_slice()));
            }
        }
    }
    found
}
