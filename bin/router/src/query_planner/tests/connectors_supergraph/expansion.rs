use super::{parse_schema, CATALOG, INVENTORY, LIBRARY, NODES};
use crate::query_planner::connectors::{
    expand::{expand, SupergraphDocument},
    ConnectorDefinitions,
};

#[test]
fn preserves_graphql_join_metadata() {
    use graphql_tools::parser::schema::{Definition, Directive, TypeDefinition, Value};

    let metadata = |sdl: &SupergraphDocument, graph: &str| {
        let mut entries = Vec::new();
        let mut record = |coordinate: &str, dirs: &[Directive<'static, String>], implicit_field| {
            for dir in dirs.iter().filter(|dir| dir.name.starts_with("join__")) {
                let mut args = dir.arguments.clone();
                let mut belongs = false;
                for (name, value) in &mut args {
                    match (name.as_str(), value) {
                        ("graph", Value::Enum(id)) => belongs = id == graph,
                        ("graphs", Value::List(ids)) => {
                            ids.retain(|id| matches!(id, Value::Enum(id) if id == graph));
                            belongs = !ids.is_empty();
                        }
                        _ => {}
                    }
                }
                if belongs
                    || (dir.name == "join__graph" && coordinate == format!("join__Graph.{graph}"))
                {
                    entries.push((coordinate.to_owned(), dir.name.clone(), args));
                }
            }
            if implicit_field && !dirs.iter().any(|dir| dir.name == "join__field") {
                entries.push((
                    coordinate.to_owned(),
                    "join__field".into(),
                    vec![("graph".into(), Value::Enum(graph.into()))],
                ));
            }
        };
        for def in &sdl.definitions {
            let def = match def {
                Definition::SchemaDefinition(def) => {
                    record("schema", &def.directives, false);
                    continue;
                }
                Definition::TypeDefinition(def) => def,
                _ => continue,
            };
            let (name, dirs) = match def {
                TypeDefinition::Object(def) => (&def.name, &def.directives),
                TypeDefinition::Interface(def) => (&def.name, &def.directives),
                TypeDefinition::InputObject(def) => (&def.name, &def.directives),
                TypeDefinition::Enum(def) => (&def.name, &def.directives),
                TypeDefinition::Union(def) => (&def.name, &def.directives),
                TypeDefinition::Scalar(def) => (&def.name, &def.directives),
            };
            record(name, dirs, false);
            let owner = dirs.iter().any(|dir| {
                dir.name == "join__type"
                    && dir.arguments.iter().any(|(key, value)| {
                        key == "graph" && matches!(value, Value::Enum(id) if id == graph)
                    })
            });
            match def {
                TypeDefinition::Object(def) => {
                    for field in &def.fields {
                        record(&format!("{name}.{}", field.name), &field.directives, owner);
                    }
                }
                TypeDefinition::Interface(def) => {
                    for field in &def.fields {
                        record(&format!("{name}.{}", field.name), &field.directives, owner);
                    }
                }
                TypeDefinition::InputObject(def) => {
                    for field in &def.fields {
                        record(&format!("{name}.{}", field.name), &field.directives, owner);
                    }
                }
                TypeDefinition::Enum(def) => {
                    for value in &def.values {
                        record(&format!("{name}.{}", value.name), &value.directives, false);
                    }
                }
                _ => {}
            }
        }
        entries
    };
    for (sdl, graph) in [
        (INVENTORY, "INVENTORY"),
        (LIBRARY, "CATALOG"),
        (NODES, "READING"),
    ] {
        let original = parse_schema(sdl);
        let definitions = ConnectorDefinitions::from_supergraph(&original)
            .unwrap()
            .unwrap();
        let (expanded, _) = expand(&original, &definitions).unwrap();
        assert_eq!(
            metadata(&expanded, graph),
            metadata(&original, graph),
            "{graph}"
        );
    }
}

#[test]
fn rejects_invalid_connector_expansion() {
    for (sdl, from, to, coordinate, reason) in [
        (
            CATALOG,
            "{$this.reference}",
            "{$this}",
            "Observation @http (catalog)",
            "whole $this variable",
        ),
        (
            CATALOG,
            "/plants/{$this.id}/observations",
            "/plants/{$this}/observations",
            "Plant.observations @http (catalog)",
            "whole $this variable",
        ),
        (
            NODES,
            "{$args.id}",
            "{$args}",
            "Query.node @connect (nodes)",
            "whole $args variable",
        ),
        (
            INVENTORY,
            "{$this.id}",
            "{$this}",
            "Stock.leadTime @connect (rest)",
            "whole $this variable",
        ),
        (
            NODES,
            "{$args.id}",
            "sample",
            "Query.node @connect (nodes)",
            "no statically known key fields",
        ),
        (
            NODES,
            "{$args.id}",
            "{$args.missing}",
            "Query.node @connect (nodes)",
            "unknown field Node.missing",
        ),
        (
            NODES,
            "{$args.id}",
            "{$args.id.value}",
            "Query.node @connect (nodes)",
            "complete key path for Node.id",
        ),
        (
            NODES,
            r#"__typename: \"Book\""#,
            r#"__typename: \"Unknown\""#,
            "Query.node @connect (nodes)",
            "Unknown is not a member of Node",
        ),
        (
            NODES,
            r#"__typename: \"Book\""#,
            "__typename: kind",
            "Query.node @connect (nodes)",
            "statically known __typename",
        ),
        (
            NODES,
            r#"name: "reading""#,
            r#"name: "nodes_Query_node_0""#,
            "Query.node @connect (nodes)",
            "synthetic subgraph name nodes_Query_node_0 is already in use",
        ),
        (
            INVENTORY,
            "warehouse { postcode }\", override",
            "warehouse(input: 1) { postcode }\", override",
            "Stock.leadTime @connect (rest)",
            "unsupported connector requirement on warehouse",
        ),
        (
            INVENTORY,
            "warehouse { postcode }\", override",
            "... on Stock { warehouse { postcode } }\", override",
            "Stock.leadTime @connect (rest)",
            "connector requirements must select fields",
        ),
        (
            INVENTORY,
            "warehouse { postcode }\", override",
            "warehouse } { leadTime\", override",
            "Stock.leadTime @connect (rest)",
            "invalid connector requirements",
        ),
        (
            INVENTORY,
            "warehouse { postcode }\", override",
            "warehouse {\", override",
            "Stock.leadTime @connect (rest)",
            "invalid requires",
        ),
    ] {
        assert!(sdl.contains(from), "fixture does not contain {from}");
        let original = parse_schema(&sdl.replace(from, to));
        let definitions = ConnectorDefinitions::from_supergraph(&original)
            .unwrap()
            .unwrap();
        let error = expand(&original, &definitions).unwrap_err();
        assert_eq!(error.coordinate, coordinate);
        assert!(
            error.reason.contains(reason),
            "expected {reason:?}, got {error}"
        );
    }
}

#[test]
fn rejects_subgraph_index_overflow_after_expansion() {
    use graphql_tools::parser::schema::{Definition, TypeDefinition, Value};

    let mut original = parse_schema(NODES);
    let graphs = original
        .definitions
        .iter_mut()
        .find_map(|def| match def {
            Definition::TypeDefinition(TypeDefinition::Enum(def)) if def.name == "join__Graph" => {
                Some(def)
            }
            _ => None,
        })
        .unwrap();
    let template = graphs.values.last().unwrap().clone();
    graphs.values.extend((0..u16::MAX - 1).map(|i| {
        let mut graph = template.clone();
        graph.name = format!("GRAPH_{i}");
        graph.directives[0].arguments[0].1 = Value::String(format!("graph_{i}"));
        graph
    }));
    let definitions = ConnectorDefinitions::from_supergraph(&original)
        .unwrap()
        .unwrap();
    let error = expand(&original, &definitions).unwrap_err();
    assert_eq!(error.coordinate, "join__Graph");
    assert_eq!(error.reason, "too many subgraphs after connector expansion");
}
