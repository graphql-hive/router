use std::fmt::Write;

use ahash::HashMap;
use graphql_tools::static_graphql::schema::{
    Definition, Directive, Document, Field, TypeDefinition, Value,
};

/// One blake3 hash per subgraph, over the parts of the supergraph that belong to it through
/// its `@join__*` directives. A publish only changes the keys of subgraphs whose part changed.
#[derive(Debug, Default)]
pub struct SubgraphSchemaHashes(HashMap<String, [u8; 32]>);

impl SubgraphSchemaHashes {
    pub fn from_supergraph(document: &Document) -> Self {
        let graphs = join_graphs(document);
        let mut hashes = HashMap::default();
        for (graph_id, name) in graphs {
            let mut types: Vec<String> = document
                .definitions
                .iter()
                .filter_map(|definition| match definition {
                    Definition::TypeDefinition(type_definition) => {
                        print_type(type_definition, &graph_id)
                    }
                    _ => None,
                })
                .collect();
            types.sort_unstable();
            let mut hasher = blake3::Hasher::new();
            for printed in &types {
                super::key::part(&mut hasher, printed.as_bytes());
            }
            hashes.insert(name, *hasher.finalize().as_bytes());
        }
        Self(hashes)
    }

    /// Keyed by the subgraph name the planner puts in `service_name`.
    pub fn get(&self, subgraph_name: &str) -> Option<&[u8; 32]> {
        self.0.get(subgraph_name)
    }

    /// Every subgraph of the supergraph.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }
}

/// `(enum value, subgraph name)` from `enum join__Graph`.
pub(super) fn join_graphs(document: &Document) -> Vec<(String, String)> {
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

pub(super) fn argument<'a>(directive: &'a Directive, name: &str) -> Option<&'a Value> {
    directive
        .arguments
        .iter()
        .find(|(arg, _)| arg == name)
        .map(|(_, value)| value)
}

fn is_graph(directive: &Directive, graph_id: &str) -> bool {
    matches!(argument(directive, "graph"), Some(Value::Enum(g)) if g == graph_id)
}

/// The directives named `name` that belong to `graph_id`, printed without `graph`. `None` when
/// there are directives named `name` but none for this graph, so the element isn't part of it.
/// `Some` empty when there are none at all, which means every graph has it.
fn graph_directives(directives: &[Directive], name: &str, graph_id: &str) -> Option<Vec<String>> {
    let mut any = false;
    let mut printed = Vec::new();
    for directive in directives.iter().filter(|d| d.name == name) {
        any = true;
        // a directive without `graph` applies to every graph
        if argument(directive, "graph").is_none() || is_graph(directive, graph_id) {
            let mut args: Vec<String> = directive
                .arguments
                .iter()
                .filter(|(arg, _)| arg != "graph")
                .map(|(arg, value)| format!("{arg}:{value}"))
                .collect();
            args.sort_unstable();
            printed.push(args.join(","));
        }
    }
    if any && printed.is_empty() {
        None
    } else {
        printed.sort_unstable();
        Some(printed)
    }
}

/// The `@join__directive`s that list `graph_id`, like `@cacheTag`, printed without `graphs`.
/// A tag format that changes resets the subgraph's keys, so no entry keeps tags that no
/// longer exist.
fn graph_join_directives(directives: &[Directive], graph_id: &str) -> String {
    let mut printed: Vec<String> = directives
        .iter()
        .filter(|d| d.name == "join__directive")
        .filter(|d| {
            matches!(argument(d, "graphs"), Some(Value::List(graphs))
                if graphs.iter().any(|g| matches!(g, Value::Enum(g) if g == graph_id)))
        })
        .map(|d| {
            let mut args: Vec<String> = d
                .arguments
                .iter()
                .filter(|(arg, _)| arg != "graphs")
                .map(|(arg, value)| format!("{arg}:{value}"))
                .collect();
            args.sort_unstable();
            args.join(",")
        })
        .collect();
    printed.sort_unstable();
    printed.join(";")
}

/// Members picked by a directive like `@join__implements(graph:, interface:)`. All of them
/// when there's no such directive.
fn graph_members<'a>(
    directives: &'a [Directive],
    name: &str,
    member_arg: &str,
    graph_id: &str,
    all: &'a [String],
) -> Vec<String> {
    let mut any = false;
    let mut members: Vec<String> = Vec::new();
    for directive in directives.iter().filter(|d| d.name == name) {
        any = true;
        if is_graph(directive, graph_id) {
            if let Some(Value::String(member) | Value::Enum(member)) =
                argument(directive, member_arg)
            {
                members.push(member.clone());
            }
        }
    }
    if !any {
        members = all.to_vec();
    }
    members.sort_unstable();
    members
}

fn print_fields(out: &mut String, fields: &[Field], graph_id: &str) {
    let mut printed: Vec<String> = fields
        .iter()
        .filter_map(|field| {
            let join = graph_directives(&field.directives, "join__field", graph_id)?;
            let mut line = format!("{}(", field.name);
            for argument in &field.arguments {
                let _ = write!(line, "{}:{}", argument.name, argument.value_type);
                if let Some(default) = &argument.default_value {
                    let _ = write!(line, "={default}");
                }
                line.push(',');
            }
            let _ = write!(
                line,
                "):{}@{}#{}",
                field.field_type,
                join.join(";"),
                graph_join_directives(&field.directives, graph_id)
            );
            Some(line)
        })
        .collect();
    printed.sort_unstable();
    for line in printed {
        out.push_str(&line);
        out.push('\n');
    }
}

/// The type as this graph sees it, or `None` when the type isn't in the graph.
fn print_type(definition: &TypeDefinition, graph_id: &str) -> Option<String> {
    let directives = match definition {
        TypeDefinition::Scalar(t) => &t.directives,
        TypeDefinition::Object(t) => &t.directives,
        TypeDefinition::Interface(t) => &t.directives,
        TypeDefinition::Union(t) => &t.directives,
        TypeDefinition::Enum(t) => &t.directives,
        TypeDefinition::InputObject(t) => &t.directives,
    };
    // types without `@join__type` (join__Graph, link__Purpose, ...) aren't part of any graph
    if !directives.iter().any(|d| d.name == "join__type") {
        return None;
    }
    let join_type = graph_directives(directives, "join__type", graph_id)?;
    let mut out = String::new();
    match definition {
        TypeDefinition::Scalar(t) => {
            let _ = writeln!(out, "scalar {}", t.name);
        }
        TypeDefinition::Object(t) => {
            let implements = graph_members(
                &t.directives,
                "join__implements",
                "interface",
                graph_id,
                &t.implements_interfaces,
            );
            let _ = writeln!(out, "type {} {}", t.name, implements.join("&"));
            print_fields(&mut out, &t.fields, graph_id);
        }
        TypeDefinition::Interface(t) => {
            let implements = graph_members(
                &t.directives,
                "join__implements",
                "interface",
                graph_id,
                &t.implements_interfaces,
            );
            let _ = writeln!(out, "interface {} {}", t.name, implements.join("&"));
            print_fields(&mut out, &t.fields, graph_id);
        }
        TypeDefinition::Union(t) => {
            let members = graph_members(
                &t.directives,
                "join__unionMember",
                "member",
                graph_id,
                &t.types,
            );
            let _ = writeln!(out, "union {} {}", t.name, members.join("|"));
        }
        TypeDefinition::Enum(t) => {
            let _ = writeln!(out, "enum {}", t.name);
            let mut values: Vec<&str> = t
                .values
                .iter()
                .filter(|value| {
                    graph_directives(&value.directives, "join__enumValue", graph_id).is_some()
                })
                .map(|value| value.name.as_str())
                .collect();
            values.sort_unstable();
            out.push_str(&values.join(","));
            out.push('\n');
        }
        TypeDefinition::InputObject(t) => {
            let _ = writeln!(out, "input {}", t.name);
            let mut fields: Vec<String> = t
                .fields
                .iter()
                .filter_map(|field| {
                    let join = graph_directives(&field.directives, "join__field", graph_id)?;
                    let mut line = format!("{}:{}", field.name, field.value_type);
                    if let Some(default) = &field.default_value {
                        let _ = write!(line, "={default}");
                    }
                    let _ = write!(line, "@{}", join.join(";"));
                    Some(line)
                })
                .collect();
            fields.sort_unstable();
            for line in fields {
                out.push_str(&line);
                out.push('\n');
            }
        }
    }
    let _ = writeln!(
        out,
        "@{}#{}",
        join_type.join(";"),
        graph_join_directives(directives, graph_id)
    );
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query_planner::utils::parsing::parse_schema;

    const SUPERGRAPH: &str = r#"
schema @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION) { query: Query }
directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
scalar join__FieldSet
enum join__Graph {
  PRODUCTS @join__graph(name: "products", url: "http://products")
  REVIEWS @join__graph(name: "reviews", url: "http://reviews")
}
type Query @join__type(graph: PRODUCTS) @join__type(graph: REVIEWS) {
  topProducts(first: Int = 5): [Product] @join__field(graph: PRODUCTS)
}
type Product @join__type(graph: PRODUCTS, key: "upc") @join__type(graph: REVIEWS, key: "upc") {
  upc: String!
  name: String @join__field(graph: PRODUCTS)
  REVIEWS_FIELD
}
"#;

    fn hashes(reviews_field: &str) -> SubgraphSchemaHashes {
        let sdl = SUPERGRAPH.replace("REVIEWS_FIELD", reviews_field);
        SubgraphSchemaHashes::from_supergraph(&parse_schema(&sdl))
    }

    #[test]
    fn only_the_changed_subgraph_gets_a_new_hash() {
        let before = hashes("reviews: [String] @join__field(graph: REVIEWS)");
        let after = hashes("reviews: [Int] @join__field(graph: REVIEWS)");
        assert_eq!(before.get("products"), after.get("products"));
        assert_ne!(before.get("reviews"), after.get("reviews"));
        assert!(before.get("missing").is_none());
    }

    #[test]
    fn cache_tag_formats_change_only_their_subgraphs_hash() {
        let tagged = |format: &str| {
            hashes(&format!(
                "reviews: [String] @join__field(graph: REVIEWS) @join__directive(graphs: [REVIEWS], name: \"federation__cacheTag\", args: {{format: \"{format}\"}})"
            ))
        };
        let untagged = hashes("reviews: [String] @join__field(graph: REVIEWS)");
        let a = tagged("reviews-{$key.upc}");
        let b = tagged("review-{$key.upc}");
        assert_ne!(untagged.get("reviews"), a.get("reviews"));
        assert_ne!(a.get("reviews"), b.get("reviews"));
        assert_eq!(untagged.get("products"), a.get("products"));
        assert_eq!(a.get("products"), b.get("products"));
    }

    #[test]
    fn arguments_change_the_hash() {
        let a = SubgraphSchemaHashes::from_supergraph(&parse_schema(
            &SUPERGRAPH.replace("REVIEWS_FIELD", ""),
        ));
        let b = SubgraphSchemaHashes::from_supergraph(&parse_schema(
            &SUPERGRAPH
                .replace("REVIEWS_FIELD", "")
                .replace("first: Int = 5", "first: Int = 10"),
        ));
        assert_ne!(a.get("products"), b.get("products"));
        assert_eq!(a.get("reviews"), b.get("reviews"));
    }
}
