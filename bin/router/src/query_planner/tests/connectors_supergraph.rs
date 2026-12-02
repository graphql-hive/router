use crate::query_planner::{
    connectors::{ConnectVersion, ConnectorHttpMethod, HeaderValue},
    planner::Planner,
    utils::parsing::parse_schema,
};

const CATALOG: &str = include_str!("fixtures/connectors/catalog/supergraph.graphql");
const LIBRARY: &str = include_str!("fixtures/connectors/library/supergraph.graphql");

#[test]
fn decodes_unimported_connect_directives() {
    let sdl = include_str!("fixtures/connectors/namespaces/supergraph.graphql");
    let planner = Planner::new_from_supergraph(&parse_schema(sdl), Default::default()).unwrap();
    let definitions = planner.connectors.as_ref().unwrap();
    for (graph, source, field, url) in [
        ("WEATHER", "weather", "forecast", "/forecast/{$args.city}"),
        ("ALERTS", "alerts", "latestAlert", "/latest"),
    ] {
        let graph = &definitions.graphs[graph];
        assert_eq!(graph.sources[source].name, source);
        assert_eq!(graph.connectors.len(), 1);
        let connector = &graph.connectors[0];
        assert_eq!(connector.position.field_name.as_deref(), Some(field));
        assert_eq!(connector.source.as_deref(), Some(source));
        assert_eq!(connector.http.as_ref().unwrap().url, url);
    }
}

#[test]
fn decodes_composed_connectors_by_graph_and_coordinate() {
    let planner = Planner::new_from_supergraph(&parse_schema(CATALOG), Default::default()).unwrap();
    let connectors = planner.connectors.as_ref().unwrap();
    let catalog = &connectors.graphs["CATALOG"];
    assert_eq!(catalog.subgraph, "catalog");
    assert_eq!(catalog.version, ConnectVersion::V0_3);
    let storefront = &connectors.graphs["STOREFRONT"];
    assert_eq!(storefront.version, ConnectVersion::V0_2);
    let status = &connectors.graphs["STATUS"];
    assert_eq!(status.version, ConnectVersion::V0_2);
    assert_eq!(
        status.sources["catalog"].http.base_url,
        "https://status.example.com"
    );

    let source = &catalog.sources["catalog"];
    assert_eq!(
        source.http.base_url,
        "https://catalog.example.com/store?region=eu"
    );
    assert_eq!(source.http.path.as_deref(), Some("$config.apiPath"));
    assert_eq!(
        source.http.query_params.as_deref(),
        Some("locale: $config.locale")
    );
    assert_eq!(source.http.headers[0].name, "x-client-id");
    assert_eq!(
        source.http.headers[0].value,
        HeaderValue::From("x-shop-id".into())
    );
    assert_eq!(source.is_success.as_deref(), Some("$status->lt(400)"));
    let errors = source.errors.as_ref().unwrap();
    assert_eq!(errors.message.as_deref(), Some("$.error.detail"));
    assert_eq!(
        errors.extensions.as_deref(),
        Some("upstreamCode: error.code")
    );

    let find = |ty, field| {
        catalog
            .connectors
            .iter()
            .find(|c| c.position.type_name == ty && c.position.field_name.as_deref() == field)
            .unwrap()
    };
    let plants = find("Query", Some("plants"));
    assert_eq!(plants.selection, "$.items { id: sku name: label }");
    let http = plants.http.as_ref().unwrap();
    assert_eq!(http.method, ConnectorHttpMethod::Get);
    assert_eq!(http.url, "/plants?order=name");
    assert_eq!(http.path.as_deref(), Some("$args.path"));
    assert_eq!(http.query_params.as_deref(), Some("limit: $args.limit"));
    let entity = find("Query", Some("plant"));
    assert!(entity.entity);
    assert_eq!(entity.id.as_deref(), Some("plantBySku"));
    assert_eq!(entity.source.as_deref(), Some("catalog"));
    assert_eq!(
        entity.http.as_ref().unwrap().headers[0].value,
        HeaderValue::Value("{$env.CATALOG_TOKEN}".into())
    );
    assert_eq!(
        find("Plant", Some("observations"))
            .http
            .as_ref()
            .unwrap()
            .url,
        "/plants/{$this.id}/observations"
    );
    assert_eq!(
        find("Observation", None).batch.as_ref().unwrap().max_size,
        Some(25)
    );

    let mutation = find("Mutation", Some("recordObservation"));
    assert_eq!(mutation.is_success.as_deref(), Some("$status->eq(201)"));
    assert_eq!(
        mutation.errors.as_ref().unwrap().message.as_deref(),
        Some("$.detail")
    );
    let http = mutation.http.as_ref().unwrap();
    assert_eq!(http.method, ConnectorHttpMethod::Post);
    assert_eq!(
        http.body.as_deref(),
        Some("sku: $args.plant notes: $args.notes")
    );

    assert_eq!(find("Query", Some("catalogStatus")).selection, "$");
    assert!(storefront
        .connectors
        .iter()
        .any(|c| c.position.field_name.as_deref() == Some("catalogStatus")));
    assert_eq!(
        planner.supergraph().subgraph_endpoint_map["catalog"],
        "none"
    );
}

#[test]
fn decodes_v04_virtual_abstract_and_interface_object_connectors() {
    let planner = Planner::new_from_supergraph(&parse_schema(LIBRARY), Default::default()).unwrap();
    let connectors = planner.connectors.as_ref().unwrap();
    let directory = &connectors.graphs["DIRECTORY"];
    assert_eq!(directory.version, ConnectVersion::V0_4);
    assert!(directory
        .connectors
        .iter()
        .any(|c| c.position.type_name == "Publication" && c.position.field_name.is_none()));
    let virtual_connector = directory
        .connectors
        .iter()
        .find(|c| c.position.field_name.as_deref() == Some("circulationVersion"))
        .unwrap();
    assert!(virtual_connector.http.is_none());
    assert_eq!(virtual_connector.selection, "$(\"v1\")");
    let search = &connectors.graphs["SEARCH"];
    assert_eq!(
        search
            .connectors
            .iter()
            .filter(|c| c.selection.contains("... category->match("))
            .count(),
        2
    );
    assert!(!connectors.graphs.contains_key("CATALOG"));
}

#[test]
fn decodes_every_graph_and_keeps_repeatable_applications() {
    assert!(CATALOG.contains(r#"graphs: [STATUS, STOREFRONT], name: "connect""#));
    let planner = Planner::new_from_supergraph(&parse_schema(CATALOG), Default::default()).unwrap();
    let connectors = planner.connectors.as_ref().unwrap();
    for graph in ["CATALOG", "STATUS", "STOREFRONT"] {
        assert_eq!(
            connectors.graphs[graph]
                .connectors
                .iter()
                .filter(|c| c.position.field_name.as_deref() == Some("catalogStatus"))
                .count(),
            1
        );
    }
    let type_connectors = connectors.graphs["CATALOG"]
        .connectors
        .iter()
        .filter(|c| c.position.type_name == "Observation" && c.position.field_name.is_none())
        .collect::<Vec<_>>();
    assert_eq!(type_connectors.len(), 2);
    assert!(type_connectors.iter().any(|c| c.batch.is_some()));
    assert!(type_connectors
        .iter()
        .any(|c| c.http.as_ref().unwrap().url == "/observation/{$this.reference}"));
}

#[test]
fn malformed_connector_literals_fail_load_with_coordinates() {
    for (valid, invalid, coordinate, reason) in [
        (
            r#"path: "$args.path""#,
            r#"path: ["v1"]"#,
            "Query.plants",
            "string",
        ),
        (
            r#"queryParams: "limit: $args.limit""#,
            r#"queryParams: {limit: 1}"#,
            "Query.plants",
            "string",
        ),
        (
            r#"selection: "$.items { id: sku name: label }""#,
            r#"selection: PLANTS"#,
            "Query.plants",
            "enum",
        ),
        (
            r#"GET: "/plants?order=name""#,
            r#"GET: "/plants", POST: "/plants""#,
            "Query.plants",
            "exactly one HTTP method",
        ),
        (
            r#"name: "x-client-id", from: "x-shop-id""#,
            r#"name: "x-client-id""#,
            "schema",
            "exactly one of from or value",
        ),
        ("maxSize: 25", "maxSize: 0", "Observation", "positive"),
        (
            "batch: {maxSize: 25}",
            "batch: [25]",
            "Observation",
            "object",
        ),
        (
            "maxSize: 25",
            "maxSize: 25, maxSize: 50",
            "Observation",
            "duplicate object field",
        ),
        (
            r#"graphs: [STATUS, STOREFRONT], name: "connect""#,
            r#"graphs: [STATUS, MISSING], name: "connect""#,
            "Query.catalogStatus",
            "unknown graph",
        ),
        (
            r#"source: "catalog", http: {GET: "/plants/{$this.id}/observations"}"#,
            r#"source: "unknown", http: {GET: "/plants/{$this.id}/observations"}"#,
            "Plant.observations",
            "unknown source",
        ),
        (
            "connect/v0.2",
            "connect/v0.5",
            "schema",
            "unsupported connect version",
        ),
    ] {
        assert!(CATALOG.contains(valid), "missing fixture value {valid}");
        let document = parse_schema(&CATALOG.replace(valid, invalid));
        let error = Planner::new_from_supergraph(&document, Default::default())
            .err()
            .expect(invalid)
            .to_string();
        assert!(
            error.contains(coordinate) && error.contains(reason),
            "{error}"
        );
    }
}
