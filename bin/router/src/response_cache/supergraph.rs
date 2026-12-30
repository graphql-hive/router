//! Reading what composition wrote in a supergraph: its subgraphs and their `@join__*`
//! directives.

use ahash::HashMap as AHashMap;
use graphql_tools::static_graphql::schema::{
    Definition, Directive, Document, TypeDefinition, Value,
};

/// `enum join__Graph`: each value's subgraph name.
pub type JoinGraphs = AHashMap<String, String>;

/// The supergraph's [`JoinGraphs`].
pub fn join_graphs(document: &Document) -> JoinGraphs {
    document
        .definitions
        .iter()
        .find_map(|definition| match definition {
            Definition::TypeDefinition(TypeDefinition::Enum(e)) if e.name == "join__Graph" => {
                Some(e)
            }
            _ => None,
        })
        .map(|join_graph| {
            join_graph
                .values
                .iter()
                .filter_map(|value| {
                    let directive = value.directives.iter().find(|d| d.name == "join__graph")?;
                    let name = argument(directive, "name")?;
                    let Value::String(name) = name else {
                        return None;
                    };
                    Some((value.name.clone(), name.clone()))
                })
                .collect()
        })
        .unwrap_or_default()
}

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
