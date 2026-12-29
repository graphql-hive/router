use super::{CATALOG, INVENTORY, LIBRARY, NAMESPACES, NODES, REPORTS};
use crate::query_planner::{
    connectors::{expand::expand, ConnectorDefinitions},
    consumer_schema::ConsumerSchema,
    state::supergraph_state::SchemaDocument,
    tests::testkit::read_supergraph,
    utils::parsing::parse_schema,
};
use std::error::Error;

fn expand_and_check_consumer_schema(fixture: &str) -> Result<SchemaDocument, Box<dyn Error>> {
    let original = parse_schema(&read_supergraph(fixture));
    let connectors = ConnectorDefinitions::from_supergraph(&original)?.unwrap();
    let (expanded, _) = expand(&original, &connectors)?;
    assert_eq!(
        ConsumerSchema::new_from_supergraph(&expanded, false)
            .document
            .to_string(),
        ConsumerSchema::new_from_supergraph(&original, false)
            .document
            .to_string()
    );
    Ok(expanded)
}

fn synthetic_join_metadata(expanded: &SchemaDocument) -> String {
    expanded
        .to_string()
        .lines()
        .filter(|line| line.contains("@join__") && line.contains("CONNECTOR_"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn expands_catalog() -> Result<(), Box<dyn Error>> {
    let [rover, hive] = CATALOG;
    let expanded = expand_and_check_consumer_schema(rover)?;

    insta::assert_snapshot!(synthetic_join_metadata(&expanded), @r#"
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
    type Mutation @join__type(graph: CONNECTOR_0) @join__type(graph: CONNECTOR_7) {
      recordObservation(plant: ID!, notes: String!): Observation @join__field(graph: CONNECTOR_0)
      clearHealth: Boolean @join__field(graph: CONNECTOR_7)
    type Observation @join__type(graph: CONNECTOR_0) @join__type(graph: CONNECTOR_1, key: "id") @join__type(graph: CONNECTOR_2, key: "reference") @join__type(graph: CONNECTOR_3) {
      id: ID! @join__field(graph: CONNECTOR_0) @join__field(graph: CONNECTOR_1) @join__field(graph: CONNECTOR_2) @join__field(graph: CONNECTOR_3)
      reference: ID! @join__field(graph: CONNECTOR_1) @join__field(graph: CONNECTOR_2)
      notes: String @join__field(graph: CONNECTOR_0) @join__field(graph: CONNECTOR_1) @join__field(graph: CONNECTOR_2)
    type Plant @join__type(graph: CONNECTOR_3, key: "id") @join__type(graph: CONNECTOR_4) @join__type(graph: CONNECTOR_5, key: "id") {
      id: ID! @join__field(graph: CONNECTOR_3, external: true) @join__field(graph: CONNECTOR_4) @join__field(graph: CONNECTOR_5)
      name: String @join__field(graph: CONNECTOR_4) @join__field(graph: CONNECTOR_5)
      description: String @join__field(graph: CONNECTOR_5)
      origin: String @join__field(graph: CONNECTOR_5)
      observations: [Observation] @join__field(graph: CONNECTOR_3)
    type Query @join__type(graph: CONNECTOR_4) @join__type(graph: CONNECTOR_5) @join__type(graph: CONNECTOR_6) @join__type(graph: CONNECTOR_8) @join__type(graph: CONNECTOR_9) @join__type(graph: CONNECTOR_10) @join__type(graph: CONNECTOR_11) {
      plants(limit: Int = 10, path: [String!]! = []): [Plant] @join__field(graph: CONNECTOR_4)
      plant(id: ID!): Plant @join__field(graph: CONNECTOR_5)
      catalogStatus: String @join__field(graph: CONNECTOR_6) @join__field(graph: CONNECTOR_8) @join__field(graph: CONNECTOR_10)
      health: String @join__field(graph: CONNECTOR_9)
      shopName: String @join__field(graph: CONNECTOR_11)
    "#);

    let expanded = expand_and_check_consumer_schema(hive)?;
    insta::assert_snapshot!(synthetic_join_metadata(&expanded), @r#"
      CONNECTOR_0 @join__graph(name: "catalog_Query_plants_0", url: "none")
      CONNECTOR_1 @join__graph(name: "catalog_Query_plant_0", url: "none")
      CONNECTOR_2 @join__graph(name: "catalog_Query_catalogStatus_0", url: "none")
      CONNECTOR_3 @join__graph(name: "catalog_Plant_observations_0", url: "none")
      CONNECTOR_4 @join__graph(name: "catalog_Observation_0", url: "none")
      CONNECTOR_5 @join__graph(name: "catalog_Observation_1", url: "none")
      CONNECTOR_6 @join__graph(name: "catalog_Mutation_recordObservation_0", url: "none")
      CONNECTOR_7 @join__graph(name: "status_Query_catalogStatus_0", url: "none")
      CONNECTOR_8 @join__graph(name: "status_Query_health_0", url: "none")
      CONNECTOR_9 @join__graph(name: "status_Mutation_clearHealth_0", url: "none")
      CONNECTOR_10 @join__graph(name: "storefront_Query_catalogStatus_0", url: "none")
      CONNECTOR_11 @join__graph(name: "storefront_Query_shopName_0", url: "none")
    type Query @join__type(graph: CONNECTOR_0) @join__type(graph: CONNECTOR_1) @join__type(graph: CONNECTOR_2) @join__type(graph: CONNECTOR_7) @join__type(graph: CONNECTOR_8) @join__type(graph: CONNECTOR_10) @join__type(graph: CONNECTOR_11) {
      plants(limit: Int = 10, path: [String!]! = []): [Plant] @join__field(graph: CONNECTOR_0)
      plant(id: ID!): Plant @join__field(graph: CONNECTOR_1)
      catalogStatus: String @join__field(graph: CONNECTOR_2) @join__field(graph: CONNECTOR_7) @join__field(graph: CONNECTOR_10)
      health: String @join__field(graph: CONNECTOR_8)
      shopName: String @join__field(graph: CONNECTOR_11)
    type Plant @join__type(graph: CONNECTOR_0) @join__type(graph: CONNECTOR_1, key: "id") @join__type(graph: CONNECTOR_3, key: "id") {
      id: ID! @join__field(graph: CONNECTOR_0) @join__field(graph: CONNECTOR_1) @join__field(graph: CONNECTOR_3, external: true)
      name: String @join__field(graph: CONNECTOR_0) @join__field(graph: CONNECTOR_1)
      description: String @join__field(graph: CONNECTOR_1)
      origin: String @join__field(graph: CONNECTOR_1)
      observations: [Observation] @join__field(graph: CONNECTOR_3)
    type Observation @join__type(graph: CONNECTOR_3) @join__type(graph: CONNECTOR_4, key: "id") @join__type(graph: CONNECTOR_5, key: "reference") @join__type(graph: CONNECTOR_6) {
      id: ID! @join__field(graph: CONNECTOR_3) @join__field(graph: CONNECTOR_4) @join__field(graph: CONNECTOR_5) @join__field(graph: CONNECTOR_6)
      reference: ID! @join__field(graph: CONNECTOR_4) @join__field(graph: CONNECTOR_5)
      notes: String @join__field(graph: CONNECTOR_4) @join__field(graph: CONNECTOR_5) @join__field(graph: CONNECTOR_6)
    type Mutation @join__type(graph: CONNECTOR_6) @join__type(graph: CONNECTOR_9) {
      recordObservation(plant: ID!, notes: String!): Observation @join__field(graph: CONNECTOR_6)
      clearHealth: Boolean @join__field(graph: CONNECTOR_9)
    "#);
    Ok(())
}

#[test]
fn expands_inventory() -> Result<(), Box<dyn Error>> {
    let expanded = expand_and_check_consumer_schema(INVENTORY)?;

    insta::assert_snapshot!(synthetic_join_metadata(&expanded), @r#"
    enum Color @join__type(graph: INVENTORY) @join__type(graph: CONNECTOR_0) @join__type(graph: CONNECTOR_1) {
      RED @join__enumValue(graph: INVENTORY) @join__enumValue(graph: CONNECTOR_0) @join__enumValue(graph: CONNECTOR_1)
      GREEN @join__enumValue(graph: INVENTORY) @join__enumValue(graph: CONNECTOR_0) @join__enumValue(graph: CONNECTOR_1)
      CONNECTOR_0 @join__graph(name: "rest_Query_stock_0", url: "none")
      CONNECTOR_1 @join__graph(name: "rest_Query_compareStock_0", url: "none")
      CONNECTOR_2 @join__graph(name: "rest_Stock_leadTime_0", url: "none")
      CONNECTOR_3 @join__graph(name: "rest_Stock_available_0", url: "none")
    type Query @join__type(graph: INVENTORY) @join__type(graph: CONNECTOR_0) @join__type(graph: CONNECTOR_1) {
      stock(filter: StockFilter): [Stock!]! @join__field(graph: CONNECTOR_0)
      compareStock: StockComparison @join__field(graph: CONNECTOR_1, provides: "early { color }")
    type Stock @join__type(graph: INVENTORY, key: "id", extension: true) @join__type(graph: INVENTORY, key: "warehouse { postcode }", extension: true, resolvable: false) @join__type(graph: INVENTORY, key: "leadTime", extension: true, resolvable: false) @join__type(graph: CONNECTOR_0) @join__type(graph: CONNECTOR_1) @join__type(graph: CONNECTOR_2, key: "id warehouse { postcode }") @join__type(graph: CONNECTOR_3, key: "__typename") {
      id: ID! @join__field(graph: INVENTORY) @join__field(graph: CONNECTOR_0) @join__field(graph: CONNECTOR_1) @join__field(graph: CONNECTOR_2, external: true)
      warehouse: Warehouse @join__field(graph: INVENTORY) @join__field(graph: CONNECTOR_2, external: true)
      leadTime: Int @join__field(graph: INVENTORY, usedOverridden: true, overrideLabel: "percent(50)") @join__field(graph: CONNECTOR_2, override: "inventory", overrideLabel: "percent(50)")
      color: Color @join__field(graph: INVENTORY, external: true) @join__field(graph: CONNECTOR_0) @join__field(graph: CONNECTOR_1, external: true)
      available: Boolean @join__field(graph: CONNECTOR_3)
    type StockComparison @join__type(graph: CONNECTOR_1) {
      early: Stock @join__field(graph: CONNECTOR_1)
      late: Stock @join__field(graph: CONNECTOR_1)
    input StockFilter @join__type(graph: INVENTORY) @join__type(graph: CONNECTOR_0) {
      color: Color! = GREEN @join__field(graph: INVENTORY, type: "Color!") @join__field(graph: CONNECTOR_0, type: "Color")
      warehouse: WarehouseFilter @join__field(graph: INVENTORY) @join__field(graph: CONNECTOR_0)
    type Warehouse @join__type(graph: INVENTORY) @join__type(graph: CONNECTOR_2) {
      postcode: String! @join__field(graph: INVENTORY) @join__field(graph: CONNECTOR_2, external: true)
    input WarehouseFilter @join__type(graph: INVENTORY) @join__type(graph: CONNECTOR_0) {
      name: String @join__field(graph: INVENTORY) @join__field(graph: CONNECTOR_0)
    "#);
    Ok(())
}

#[test]
fn expands_library() -> Result<(), Box<dyn Error>> {
    let [rover, hive] = LIBRARY;
    let expanded = expand_and_check_consumer_schema(rover)?;

    insta::assert_snapshot!(synthetic_join_metadata(&expanded), @r#"
    type Collection @join__type(graph: CONNECTOR_4) {
      id: ID! @join__field(graph: CONNECTOR_4)
      label: String! @join__field(graph: CONNECTOR_4)
    interface DirectoryEntry @join__type(graph: CONNECTOR_5) {
      id: ID! @join__field(graph: CONNECTOR_5)
      CONNECTOR_0 @join__graph(name: "directory_Publication_0", url: "none")
      CONNECTOR_1 @join__graph(name: "directory_Publication_location_0", url: "none")
      CONNECTOR_2 @join__graph(name: "directory_Query_publicationSample_0", url: "none")
      CONNECTOR_3 @join__graph(name: "directory_Query_circulationVersion_0", url: "none")
      CONNECTOR_4 @join__graph(name: "search_Query_find_0", url: "none")
      CONNECTOR_5 @join__graph(name: "search_Query_directoryEntries_0", url: "none")
    type Librarian @join__type(graph: CONNECTOR_4) {
      id: ID! @join__field(graph: CONNECTOR_4)
      displayName: String! @join__field(graph: CONNECTOR_4)
    interface Publication @join__type(graph: CATALOG, key: "id") @join__type(graph: CATALOG, key: "code") @join__type(graph: CONNECTOR_0, isInterfaceObject: true, key: "id") @join__type(graph: CONNECTOR_1, isInterfaceObject: true, key: "id") @join__type(graph: CONNECTOR_2, isInterfaceObject: true, resolvable: false, key: "id") @join__type(graph: CONNECTOR_2, isInterfaceObject: true, resolvable: false, key: "code") {
      id: ID! @join__field(graph: CATALOG) @join__field(graph: CONNECTOR_0) @join__field(graph: CONNECTOR_1, external: true) @join__field(graph: CONNECTOR_2)
      code: String! @join__field(graph: CATALOG) @join__field(graph: CONNECTOR_2)
      inStock: Boolean @join__field(graph: CONNECTOR_0)
      location: String @join__field(graph: CONNECTOR_1)
    type PublicEntry implements DirectoryEntry @join__type(graph: CONNECTOR_5) @join__implements(graph: CONNECTOR_5, interface: "DirectoryEntry") {
      id: ID! @join__field(graph: CONNECTOR_5)
      title: String! @join__field(graph: CONNECTOR_5)
    type Query @join__type(graph: CATALOG) @join__type(graph: CONNECTOR_2) @join__type(graph: CONNECTOR_3) @join__type(graph: CONNECTOR_4) @join__type(graph: CONNECTOR_5) {
      publicationSample: Publication @join__field(graph: CONNECTOR_2)
      circulationVersion: String @join__field(graph: CONNECTOR_3)
      find(q: String!): [SearchResult!]! @join__field(graph: CONNECTOR_4)
      directoryEntries: [DirectoryEntry!]! @join__field(graph: CONNECTOR_5)
    union SearchResult @join__type(graph: CONNECTOR_4) @join__unionMember(graph: CONNECTOR_4, member: "Collection") @join__unionMember(graph: CONNECTOR_4, member: "Librarian") = Collection | Librarian
    type StaffEntry implements DirectoryEntry @join__type(graph: CONNECTOR_5) @join__implements(graph: CONNECTOR_5, interface: "DirectoryEntry") {
      id: ID! @join__field(graph: CONNECTOR_5)
      department: String! @join__field(graph: CONNECTOR_5)
    "#);

    let expanded = expand_and_check_consumer_schema(hive)?;
    insta::assert_snapshot!(synthetic_join_metadata(&expanded), @r#"
      CONNECTOR_0 @join__graph(name: "directory_Query_publicationSample_0", url: "none")
      CONNECTOR_1 @join__graph(name: "directory_Query_circulationVersion_0", url: "none")
      CONNECTOR_2 @join__graph(name: "directory_Publication_0", url: "none")
      CONNECTOR_3 @join__graph(name: "directory_Publication_location_0", url: "none")
      CONNECTOR_4 @join__graph(name: "search_Query_find_0", url: "none")
      CONNECTOR_5 @join__graph(name: "search_Query_directoryEntries_0", url: "none")
    type Query @join__type(graph: CATALOG) @join__type(graph: CONNECTOR_0) @join__type(graph: CONNECTOR_1) @join__type(graph: CONNECTOR_4) @join__type(graph: CONNECTOR_5) {
      publicationSample: Publication @join__field(graph: CONNECTOR_0)
      circulationVersion: String @join__field(graph: CONNECTOR_1)
      find(q: String!): [SearchResult!]! @join__field(graph: CONNECTOR_4)
      directoryEntries: [DirectoryEntry!]! @join__field(graph: CONNECTOR_5)
    type Collection @join__type(graph: CONNECTOR_4) {
      id: ID! @join__field(graph: CONNECTOR_4)
      label: String! @join__field(graph: CONNECTOR_4)
    type Librarian @join__type(graph: CONNECTOR_4) {
      id: ID! @join__field(graph: CONNECTOR_4)
      displayName: String! @join__field(graph: CONNECTOR_4)
    type PublicEntry implements DirectoryEntry @join__type(graph: CONNECTOR_5) @join__implements(graph: CONNECTOR_5, interface: "DirectoryEntry") {
      id: ID! @join__field(graph: CONNECTOR_5)
      title: String! @join__field(graph: CONNECTOR_5)
    type StaffEntry implements DirectoryEntry @join__type(graph: CONNECTOR_5) @join__implements(graph: CONNECTOR_5, interface: "DirectoryEntry") {
      id: ID! @join__field(graph: CONNECTOR_5)
      department: String! @join__field(graph: CONNECTOR_5)
    interface Publication @join__type(graph: CATALOG, key: "id") @join__type(graph: CATALOG, key: "code") @join__type(graph: CONNECTOR_0, isInterfaceObject: true, resolvable: false, key: "id") @join__type(graph: CONNECTOR_0, isInterfaceObject: true, resolvable: false, key: "code") @join__type(graph: CONNECTOR_2, isInterfaceObject: true, key: "id") @join__type(graph: CONNECTOR_3, isInterfaceObject: true, key: "id") {
      id: ID! @join__field(graph: CATALOG) @join__field(graph: CONNECTOR_0) @join__field(graph: CONNECTOR_2) @join__field(graph: CONNECTOR_3, external: true)
      code: String! @join__field(graph: CATALOG) @join__field(graph: CONNECTOR_0)
      inStock: Boolean @join__field(graph: CONNECTOR_2)
      location: String @join__field(graph: CONNECTOR_3)
    interface DirectoryEntry @join__type(graph: CONNECTOR_5) {
      id: ID! @join__field(graph: CONNECTOR_5)
    union SearchResult @join__type(graph: CONNECTOR_4) @join__unionMember(graph: CONNECTOR_4, member: "Collection") @join__unionMember(graph: CONNECTOR_4, member: "Librarian") = Collection | Librarian
    "#);
    Ok(())
}

#[test]
fn expands_reports() -> Result<(), Box<dyn Error>> {
    let expanded = expand_and_check_consumer_schema(REPORTS)?;

    insta::assert_snapshot!(synthetic_join_metadata(&expanded), @r#"
      CONNECTOR_0 @join__graph(name: "reports_Query_reportTitle_0", url: "none")
      CONNECTOR_1 @join__graph(name: "reports_Query_reportText_0", url: "none")
      CONNECTOR_2 @join__graph(name: "reports_Query_reportServiceHealth_0", url: "none")
    type Query @join__type(graph: CONNECTOR_0) @join__type(graph: CONNECTOR_1) @join__type(graph: CONNECTOR_2) {
      reportTitle: String @join__directive(graphs: [CONNECTOR_0], name: "federation__cacheTag", args: {format: "daily-report"}) @join__field(graph: CONNECTOR_0)
      reportText(id: ID!): String @join__field(graph: CONNECTOR_1)
      reportServiceHealth: Boolean @join__field(graph: CONNECTOR_2)
    "#);
    Ok(())
}

#[test]
fn preserves_consumer_schema_for_nodes_and_namespaces() -> Result<(), Box<dyn Error>> {
    for fixture in NODES.into_iter().chain(NAMESPACES) {
        expand_and_check_consumer_schema(fixture)?;
    }
    Ok(())
}

#[test]
fn preserves_graphql_join_metadata() {
    use graphql_tools::parser::schema::{Definition, Directive, TypeDefinition, Value};

    let metadata = |sdl: &SchemaDocument, graph: &str| {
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
        (&[INVENTORY][..], "INVENTORY"),
        (&LIBRARY, "CATALOG"),
        (&NODES, "READING"),
    ] {
        for &path in fixture {
            let original = parse_schema(&read_supergraph(path));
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
}

#[test]
fn requirements_can_appear_on_later_field_declarations() {
    let sdl = read_supergraph(INVENTORY).replace(
        "available: Boolean @join__field(graph: REST)",
        r#"available: Boolean @join__field(graph: REST) @join__field(graph: REST, requires: "id")"#,
    );
    let original = parse_schema(&sdl);
    let definitions = ConnectorDefinitions::from_supergraph(&original)
        .unwrap()
        .unwrap();
    let (_, metadata) = expand(&original, &definitions).unwrap();
    assert_eq!(
        metadata["rest_Stock_available_0"].key.as_deref(),
        Some("id")
    );
}

#[test]
fn mappings_cannot_place_fields_from_other_subgraphs() {
    let sdl = read_supergraph(INVENTORY).replace(
        r#"selection: "id color""#,
        r#"selection: "id color visible""#,
    );
    assert!(sdl.contains("id color visible"));
    let original = parse_schema(&sdl);
    let definitions = ConnectorDefinitions::from_supergraph(&original)
        .unwrap()
        .unwrap();
    let (expanded, _) = expand(&original, &definitions).unwrap();
    let expanded = expanded.to_string();
    let visible = expanded
        .lines()
        .find(|line| line.trim_start().starts_with("visible:"))
        .unwrap();
    assert!(visible.contains("graph: INVENTORY"));
    assert!(!visible.contains("CONNECTOR_"));
}

#[test]
fn rejects_invalid_connector_expansion() {
    const INVENTORY: &[&str] = &[super::INVENTORY];
    const CATALOG: &[&str] = &super::CATALOG;
    const NODES: &[&str] = &super::NODES;
    for (fixtures, from, to, coordinate, reason) in [
        (
            INVENTORY,
            "available: Boolean @join__field(graph: REST)",
            "available: Boolean @join__field(graph: INVENTORY)",
            "Stock.available @connect (rest)",
            "connector subgraph rest does not declare field Stock.available",
        ),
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
        for &fixture in fixtures {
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
}

#[test]
fn rejects_subgraph_index_overflow_after_expansion() {
    use graphql_tools::parser::schema::{Definition, TypeDefinition, Value};

    for fixture in NODES {
        let mut original = parse_schema(&read_supergraph(fixture));
        let graphs = original
            .definitions
            .iter_mut()
            .find_map(|def| match def {
                Definition::TypeDefinition(TypeDefinition::Enum(def))
                    if def.name == "join__Graph" =>
                {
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
}
