use super::{CATALOG, INVENTORY, LIBRARY, NAMESPACES, NODES, REPORTS};
use crate::query_planner::{
    connectors::{
        expand::{expand, SupergraphDocument},
        ConnectorDefinitions,
    },
    consumer_schema::ConsumerSchema,
    planner::Planner,
    tests::testkit::read_supergraph,
    utils::parsing::parse_schema,
};
use std::error::Error;

fn expand_and_check_consumer_schema(fixture: &str) -> Result<SupergraphDocument, Box<dyn Error>> {
    let original = parse_schema(&read_supergraph(fixture));
    let planner = Planner::new_from_supergraph(&original, Default::default())?;
    let connectors = planner.connectors.as_ref().unwrap();
    let (expanded, synthetic) = expand(&original, connectors)?;
    assert_eq!(
        ConsumerSchema::new_from_supergraph(&expanded, false)
            .document
            .to_string(),
        ConsumerSchema::new_from_supergraph(&original, false)
            .document
            .to_string()
    );
    assert_eq!(connectors.synthetic, synthetic);
    Ok(expanded)
}

#[test]
fn expands_catalog() -> Result<(), Box<dyn Error>> {
    let expanded = expand_and_check_consumer_schema(CATALOG)?;

    insta::assert_snapshot!(expanded.to_string(), @r#"
    schema @link(url: "https://specs.apollo.dev/link/v1.0") @link(url: "https://specs.apollo.dev/join/v0.5", for: EXECUTION) @link(url: "https://specs.apollo.dev/connect/v0.3", for: EXECUTION) {
      query: Query
      mutation: Mutation
    }

    directive @join__directive(graphs: [join__Graph!], name: String!, args: join__DirectiveArguments) repeatable on SCHEMA | OBJECT | INTERFACE | FIELD_DEFINITION

    directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

    directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean, overrideLabel: String, contextArguments: [join__ContextArgument!]) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

    directive @join__graph(name: String!, url: String!) on ENUM_VALUE

    directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE

    directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

    directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

    directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

    input join__ContextArgument {
      name: String!
      type: String!
      context: String!
      selection: join__FieldValue!
    }

    scalar join__DirectiveArguments

    scalar join__FieldSet

    scalar join__FieldValue

    enum join__Graph {
      CONNECTOR_0 @join__graph(name: "catalog_Mutation_recordObservation_0", url: "none")
      CONNECTOR_1 @join__graph(name: "catalog_Observation_0", url: "none")
      CONNECTOR_2 @join__graph(name: "catalog_Observation_1", url: "none")
      CONNECTOR_3 @join__graph(name: "catalog_Plant_observations_0", url: "none")
      CONNECTOR_4 @join__graph(name: "catalog_Query_plants_0", url: "none")
      CONNECTOR_5 @join__graph(name: "catalog_Query_plant_0", url: "none")
      CONNECTOR_6 @join__graph(name: "catalog_Query_catalogStatus_0", url: "none")
      CONNECTOR_7 @join__graph(name: "status_Mutation_clearHealth_0", url: "none")
      CONNECTOR_8 @join__graph(name: "status_Query_catalogStatus_0", url: "none")
      CONNECTOR_9 @join__graph(name: "status_Query_health_0", url: "none")
      CONNECTOR_10 @join__graph(name: "storefront_Query_catalogStatus_0", url: "none")
      CONNECTOR_11 @join__graph(name: "storefront_Query_shopName_0", url: "none")
    }

    scalar link__Import

    enum link__Purpose {
      "`SECURITY` features provide metadata necessary to securely resolve fields." SECURITY
      "`EXECUTION` features provide metadata necessary for operation execution." EXECUTION
    }

    type Mutation @join__type(graph: CONNECTOR_0) @join__type(graph: CONNECTOR_7) {
      recordObservation(plant: ID!, notes: String!): Observation @join__field(graph: CONNECTOR_0)
      clearHealth: Boolean @join__field(graph: CONNECTOR_7)
    }

    type Observation @join__type(graph: CONNECTOR_0) @join__type(graph: CONNECTOR_1, key: "id") @join__type(graph: CONNECTOR_2, key: "reference") @join__type(graph: CONNECTOR_3) {
      id: ID! @join__field(graph: CONNECTOR_0) @join__field(graph: CONNECTOR_1) @join__field(graph: CONNECTOR_2) @join__field(graph: CONNECTOR_3)
      reference: ID! @join__field(graph: CONNECTOR_1) @join__field(graph: CONNECTOR_2)
      notes: String @join__field(graph: CONNECTOR_0) @join__field(graph: CONNECTOR_1) @join__field(graph: CONNECTOR_2)
    }

    type Plant @join__type(graph: CONNECTOR_3, key: "id") @join__type(graph: CONNECTOR_4) @join__type(graph: CONNECTOR_5, key: "id") {
      id: ID! @join__field(graph: CONNECTOR_3, external: true) @join__field(graph: CONNECTOR_4) @join__field(graph: CONNECTOR_5)
      name: String @join__field(graph: CONNECTOR_4) @join__field(graph: CONNECTOR_5)
      description: String @join__field(graph: CONNECTOR_5)
      origin: String @join__field(graph: CONNECTOR_5)
      observations: [Observation] @join__field(graph: CONNECTOR_3)
    }

    type Query @join__type(graph: CONNECTOR_4) @join__type(graph: CONNECTOR_5) @join__type(graph: CONNECTOR_6) @join__type(graph: CONNECTOR_8) @join__type(graph: CONNECTOR_9) @join__type(graph: CONNECTOR_10) @join__type(graph: CONNECTOR_11) {
      plants(limit: Int = 10, path: [String!]! = []): [Plant] @join__field(graph: CONNECTOR_4)
      plant(id: ID!): Plant @join__field(graph: CONNECTOR_5)
      catalogStatus: String @join__field(graph: CONNECTOR_6) @join__field(graph: CONNECTOR_8) @join__field(graph: CONNECTOR_10)
      health: String @join__field(graph: CONNECTOR_9)
      shopName: String @join__field(graph: CONNECTOR_11)
    }
    "#);
    Ok(())
}

#[test]
fn expands_inventory() -> Result<(), Box<dyn Error>> {
    let expanded = expand_and_check_consumer_schema(INVENTORY)?;

    insta::assert_snapshot!(expanded.to_string(), @r#"
    schema @link(url: "https://specs.apollo.dev/link/v1.0") @link(url: "https://specs.apollo.dev/join/v0.5", for: EXECUTION) @link(url: "https://specs.apollo.dev/connect/v0.4", for: EXECUTION) {
      query: Query
    }

    directive @join__directive(graphs: [join__Graph!], name: String!, args: join__DirectiveArguments) repeatable on SCHEMA | OBJECT | INTERFACE | FIELD_DEFINITION

    directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

    directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean, overrideLabel: String, contextArguments: [join__ContextArgument!]) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

    directive @join__graph(name: String!, url: String!) on ENUM_VALUE

    directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE

    directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

    directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

    directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

    enum Color @join__type(graph: INVENTORY) @join__type(graph: CONNECTOR_0) @join__type(graph: CONNECTOR_1) {
      RED @join__enumValue(graph: INVENTORY) @join__enumValue(graph: CONNECTOR_0) @join__enumValue(graph: CONNECTOR_1)
      GREEN @join__enumValue(graph: INVENTORY) @join__enumValue(graph: CONNECTOR_0) @join__enumValue(graph: CONNECTOR_1)
    }

    input join__ContextArgument {
      name: String!
      type: String!
      context: String!
      selection: join__FieldValue!
    }

    scalar join__DirectiveArguments

    scalar join__FieldSet

    scalar join__FieldValue

    enum join__Graph {
      INVENTORY @join__graph(name: "inventory", url: "http://inventory.example.com/graphql")
      CONNECTOR_0 @join__graph(name: "rest_Query_stock_0", url: "none")
      CONNECTOR_1 @join__graph(name: "rest_Query_compareStock_0", url: "none")
      CONNECTOR_2 @join__graph(name: "rest_Stock_leadTime_0", url: "none")
      CONNECTOR_3 @join__graph(name: "rest_Stock_available_0", url: "none")
    }

    scalar link__Import

    enum link__Purpose {
      "`SECURITY` features provide metadata necessary to securely resolve fields." SECURITY
      "`EXECUTION` features provide metadata necessary for operation execution." EXECUTION
    }

    type Query @join__type(graph: INVENTORY) @join__type(graph: CONNECTOR_0) @join__type(graph: CONNECTOR_1) {
      stockById(id: ID!, filter: StockFilter): Stock @join__field(graph: INVENTORY, provides: "color")
      stock(filter: StockFilter): [Stock!]! @join__field(graph: CONNECTOR_0)
      compareStock: StockComparison @join__field(graph: CONNECTOR_1, provides: "early { color }")
    }

    type Stock @join__type(graph: INVENTORY, key: "id", extension: true) @join__type(graph: INVENTORY, key: "warehouse { postcode }", extension: true, resolvable: false) @join__type(graph: INVENTORY, key: "leadTime", extension: true, resolvable: false) @join__type(graph: CONNECTOR_0) @join__type(graph: CONNECTOR_1) @join__type(graph: CONNECTOR_2, key: "id warehouse { postcode }") @join__type(graph: CONNECTOR_3, key: "__typename") {
      id: ID! @join__field(graph: INVENTORY) @join__field(graph: CONNECTOR_0) @join__field(graph: CONNECTOR_1) @join__field(graph: CONNECTOR_2, external: true)
      warehouse: Warehouse @join__field(graph: INVENTORY) @join__field(graph: CONNECTOR_2, external: true)
      leadTime: Int @join__field(graph: INVENTORY, usedOverridden: true, overrideLabel: "percent(50)") @join__field(graph: CONNECTOR_2, override: "inventory", overrideLabel: "percent(50)")
      color: Color @join__field(graph: INVENTORY, external: true) @join__field(graph: CONNECTOR_0) @join__field(graph: CONNECTOR_1, external: true)
      visible: Boolean @join__field(graph: INVENTORY, requires: "color")
      available: Boolean @join__field(graph: CONNECTOR_3)
    }

    type StockComparison @join__type(graph: CONNECTOR_1) {
      early: Stock @join__field(graph: CONNECTOR_1)
      late: Stock @join__field(graph: CONNECTOR_1)
    }

    input StockFilter @join__type(graph: INVENTORY) @join__type(graph: CONNECTOR_0) {
      color: Color! = GREEN @join__field(graph: INVENTORY, type: "Color!") @join__field(graph: CONNECTOR_0, type: "Color")
      warehouse: WarehouseFilter @join__field(graph: INVENTORY) @join__field(graph: CONNECTOR_0)
    }

    type Warehouse @join__type(graph: INVENTORY) @join__type(graph: CONNECTOR_2) {
      postcode: String! @join__field(graph: INVENTORY) @join__field(graph: CONNECTOR_2, external: true)
    }

    input WarehouseFilter @join__type(graph: INVENTORY) @join__type(graph: CONNECTOR_0) {
      name: String @join__field(graph: INVENTORY) @join__field(graph: CONNECTOR_0)
    }
    "#);
    Ok(())
}

#[test]
fn expands_library() -> Result<(), Box<dyn Error>> {
    let expanded = expand_and_check_consumer_schema(LIBRARY)?;

    insta::assert_snapshot!(expanded.to_string(), @r#"
    schema @link(url: "https://specs.apollo.dev/link/v1.0") @link(url: "https://specs.apollo.dev/join/v0.5", for: EXECUTION) @link(url: "https://specs.apollo.dev/connect/v0.4", for: EXECUTION) {
      query: Query
    }

    directive @join__directive(graphs: [join__Graph!], name: String!, args: join__DirectiveArguments) repeatable on SCHEMA | OBJECT | INTERFACE | FIELD_DEFINITION

    directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

    directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean, overrideLabel: String, contextArguments: [join__ContextArgument!]) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

    directive @join__graph(name: String!, url: String!) on ENUM_VALUE

    directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE

    directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

    directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

    directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

    type Collection @join__type(graph: CONNECTOR_4) {
      id: ID! @join__field(graph: CONNECTOR_4)
      label: String! @join__field(graph: CONNECTOR_4)
    }

    interface DirectoryEntry @join__type(graph: CONNECTOR_5) {
      id: ID! @join__field(graph: CONNECTOR_5)
    }

    input join__ContextArgument {
      name: String!
      type: String!
      context: String!
      selection: join__FieldValue!
    }

    scalar join__DirectiveArguments

    scalar join__FieldSet

    scalar join__FieldValue

    enum join__Graph {
      CATALOG @join__graph(name: "catalog", url: "http://catalog.example.com/graphql")
      CONNECTOR_0 @join__graph(name: "directory_Publication_0", url: "none")
      CONNECTOR_1 @join__graph(name: "directory_Publication_location_0", url: "none")
      CONNECTOR_2 @join__graph(name: "directory_Query_publicationSample_0", url: "none")
      CONNECTOR_3 @join__graph(name: "directory_Query_circulationVersion_0", url: "none")
      CONNECTOR_4 @join__graph(name: "search_Query_find_0", url: "none")
      CONNECTOR_5 @join__graph(name: "search_Query_directoryEntries_0", url: "none")
    }

    type Journal implements Publication @join__implements(graph: CATALOG, interface: "Publication") @join__type(graph: CATALOG, key: "id") @join__type(graph: CATALOG, key: "code") {
      id: ID!
      code: String!
      issue: Int
      inStock: Boolean @join__field
      location: String @join__field
    }

    type Librarian @join__type(graph: CONNECTOR_4) {
      id: ID! @join__field(graph: CONNECTOR_4)
      displayName: String! @join__field(graph: CONNECTOR_4)
    }

    scalar link__Import

    enum link__Purpose {
      "`SECURITY` features provide metadata necessary to securely resolve fields." SECURITY
      "`EXECUTION` features provide metadata necessary for operation execution." EXECUTION
    }

    type Map implements Publication @join__implements(graph: CATALOG, interface: "Publication") @join__type(graph: CATALOG, key: "id") @join__type(graph: CATALOG, key: "code") {
      id: ID!
      code: String!
      scale: Int
      inStock: Boolean @join__field
      location: String @join__field
    }

    interface Publication @join__type(graph: CATALOG, key: "id") @join__type(graph: CATALOG, key: "code") @join__type(graph: CONNECTOR_0, isInterfaceObject: true, key: "id") @join__type(graph: CONNECTOR_1, isInterfaceObject: true, key: "id") @join__type(graph: CONNECTOR_2, isInterfaceObject: true, resolvable: false, key: "id") @join__type(graph: CONNECTOR_2, isInterfaceObject: true, resolvable: false, key: "code") {
      id: ID! @join__field(graph: CATALOG) @join__field(graph: CONNECTOR_0) @join__field(graph: CONNECTOR_1, external: true) @join__field(graph: CONNECTOR_2)
      code: String! @join__field(graph: CATALOG) @join__field(graph: CONNECTOR_2)
      inStock: Boolean @join__field(graph: CONNECTOR_0)
      location: String @join__field(graph: CONNECTOR_1)
    }

    type PublicEntry implements DirectoryEntry @join__type(graph: CONNECTOR_5) @join__implements(graph: CONNECTOR_5, interface: "DirectoryEntry") {
      id: ID! @join__field(graph: CONNECTOR_5)
      title: String! @join__field(graph: CONNECTOR_5)
    }

    type Query @join__type(graph: CATALOG) @join__type(graph: CONNECTOR_2) @join__type(graph: CONNECTOR_3) @join__type(graph: CONNECTOR_4) @join__type(graph: CONNECTOR_5) {
      shelf: [Publication!]! @join__field(graph: CATALOG)
      publicationSample: Publication @join__field(graph: CONNECTOR_2)
      circulationVersion: String @join__field(graph: CONNECTOR_3)
      find(q: String!): [SearchResult!]! @join__field(graph: CONNECTOR_4)
      directoryEntries: [DirectoryEntry!]! @join__field(graph: CONNECTOR_5)
    }

    union SearchResult @join__type(graph: CONNECTOR_4) @join__unionMember(graph: CONNECTOR_4, member: "Collection") @join__unionMember(graph: CONNECTOR_4, member: "Librarian") = Collection | Librarian

    type StaffEntry implements DirectoryEntry @join__type(graph: CONNECTOR_5) @join__implements(graph: CONNECTOR_5, interface: "DirectoryEntry") {
      id: ID! @join__field(graph: CONNECTOR_5)
      department: String! @join__field(graph: CONNECTOR_5)
    }
    "#);
    Ok(())
}

#[test]
fn expands_reports() -> Result<(), Box<dyn Error>> {
    let expanded = expand_and_check_consumer_schema(REPORTS)?;

    insta::assert_snapshot!(expanded.to_string(), @r#"
    schema @link(url: "https://specs.apollo.dev/link/v1.0") @link(url: "https://specs.apollo.dev/join/v0.5", for: EXECUTION) @link(url: "https://specs.apollo.dev/cacheTag/v0.1", for: EXECUTION) @link(url: "https://specs.apollo.dev/connect/v0.3", for: EXECUTION) {
      query: Query
    }

    directive @join__directive(graphs: [join__Graph!], name: String!, args: join__DirectiveArguments) repeatable on SCHEMA | OBJECT | INTERFACE | FIELD_DEFINITION

    directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

    directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean, overrideLabel: String, contextArguments: [join__ContextArgument!]) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

    directive @join__graph(name: String!, url: String!) on ENUM_VALUE

    directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE

    directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

    directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

    directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

    input join__ContextArgument {
      name: String!
      type: String!
      context: String!
      selection: join__FieldValue!
    }

    scalar join__DirectiveArguments

    scalar join__FieldSet

    scalar join__FieldValue

    enum join__Graph {
      CONNECTOR_0 @join__graph(name: "reports_Query_reportTitle_0", url: "none")
      CONNECTOR_1 @join__graph(name: "reports_Query_reportText_0", url: "none")
      CONNECTOR_2 @join__graph(name: "reports_Query_reportServiceHealth_0", url: "none")
    }

    scalar link__Import

    enum link__Purpose {
      "`SECURITY` features provide metadata necessary to securely resolve fields." SECURITY
      "`EXECUTION` features provide metadata necessary for operation execution." EXECUTION
    }

    type Query @join__type(graph: CONNECTOR_0) @join__type(graph: CONNECTOR_1) @join__type(graph: CONNECTOR_2) {
      reportTitle: String @join__directive(graphs: [CONNECTOR_0], name: "federation__cacheTag", args: {format: "daily-report"}) @join__field(graph: CONNECTOR_0)
      reportText(id: ID!): String @join__field(graph: CONNECTOR_1)
      reportServiceHealth: Boolean @join__field(graph: CONNECTOR_2)
    }
    "#);
    Ok(())
}

#[test]
fn expands_join_metadata_without_changing_the_consumer_schema() -> Result<(), Box<dyn Error>> {
    for fixture in [NODES, NAMESPACES] {
        expand_and_check_consumer_schema(fixture)?;
    }
    Ok(())
}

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
    for (fixture, graph) in [
        (INVENTORY, "INVENTORY"),
        (LIBRARY, "CATALOG"),
        (NODES, "READING"),
    ] {
        let original = parse_schema(&read_supergraph(fixture));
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
    for (fixture, from, to, coordinate, reason) in [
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
        let sdl = read_supergraph(fixture);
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

    let mut original = parse_schema(&read_supergraph(NODES));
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
