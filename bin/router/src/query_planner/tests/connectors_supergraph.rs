use crate::query_planner::{
    connectors::{ConnectVersion, ConnectorHttpMethod, HeaderValue},
    planner::Planner,
    utils::parsing::parse_schema,
};

const CATALOG: &str = include_str!("fixtures/connectors/catalog/supergraph.graphql");
const LIBRARY: &str = include_str!("fixtures/connectors/library/supergraph.graphql");
const REPORTS: &str = include_str!("fixtures/connectors/reports/supergraph.graphql");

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
    let batch = catalog
        .connectors
        .iter()
        .find(|c| c.position.type_name == "Observation" && c.batch.is_some())
        .unwrap();
    assert_eq!(batch.position.field_name, None);
    assert_eq!(batch.batch.as_ref().unwrap().max_size, Some(25));
    assert_eq!(
        batch.http.as_ref().unwrap().query_params.as_deref(),
        Some("id: $batch.id")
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

    assert_eq!(
        http.headers[0].value,
        HeaderValue::Value("application/x-www-form-urlencoded".into())
    );
    assert_eq!(find("Query", Some("catalogStatus")).selection, "$");
    let clear_health = status
        .connectors
        .iter()
        .find(|c| c.position.field_name.as_deref() == Some("clearHealth"))
        .unwrap();
    let http = clear_health.http.as_ref().unwrap();
    assert_eq!(http.method, ConnectorHttpMethod::Delete);
    assert_eq!(http.body, None);
    assert_eq!(clear_health.selection, "$(true)");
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
    let publication = directory
        .connectors
        .iter()
        .find(|c| c.position.type_name == "Publication" && c.position.field_name.is_none())
        .unwrap();
    assert_eq!(publication.source.as_deref(), Some("directory"));
    assert_eq!(publication.selection, "id inStock: available");
    assert_eq!(
        publication.http.as_ref().unwrap().url,
        "/circulation/{$this.id}"
    );
    let virtual_connector = directory
        .connectors
        .iter()
        .find(|c| c.position.field_name.as_deref() == Some("circulationVersion"))
        .unwrap();
    assert!(virtual_connector.http.is_none());
    assert_eq!(virtual_connector.selection, "$(\"v1\")");
    let search = &connectors.graphs["SEARCH"];
    for (field, url, variants) in [
        ("find", "/find", ["Collection", "Librarian"]),
        (
            "directoryEntries",
            "/entries",
            ["PublicEntry", "StaffEntry"],
        ),
    ] {
        let connector = search
            .connectors
            .iter()
            .find(|c| c.position.field_name.as_deref() == Some(field))
            .unwrap();
        assert_eq!(connector.http.as_ref().unwrap().url, url);
        assert!(connector.selection.contains("... category->match("));
        for variant in variants {
            assert!(connector
                .selection
                .contains(&format!("__typename: \"{variant}\"")));
        }
    }
    assert!(!connectors.graphs.contains_key("CATALOG"));
}

#[test]
fn decodes_report_error_scopes_and_header_overrides() {
    let planner = Planner::new_from_supergraph(&parse_schema(REPORTS), Default::default()).unwrap();
    let reports = &planner.connectors.as_ref().unwrap().graphs["REPORTS"];
    let source = &reports.sources["reports"];
    let source_errors = source.errors.as_ref().unwrap();
    assert_eq!(source_errors.message.as_deref(), Some("$.problem.title"));
    assert_eq!(
        source_errors.extensions.as_deref(),
        Some("region: $config.region")
    );
    let find = |field| {
        reports
            .connectors
            .iter()
            .find(|c| c.position.field_name.as_deref() == Some(field))
            .unwrap()
    };
    let source_only = find("reportTitle");
    assert_eq!(source_only.source.as_deref(), Some("reports"));
    assert!(source_only.errors.is_none());
    let both = find("reportText");
    assert_eq!(both.source.as_deref(), Some("reports"));
    let field_errors = both.errors.as_ref().unwrap();
    assert_eq!(field_errors.message.as_deref(), Some("$.problem.detail"));
    assert_eq!(
        field_errors.extensions.as_deref(),
        Some("statusCode: $status")
    );
    let http = both.http.as_ref().unwrap();
    assert_eq!(http.url, "/reports/{$args.id}/text");
    assert_eq!(both.selection, "$");
    assert_eq!(source.http.headers[0].name, "x-region");
    assert_eq!(
        source.http.headers[0].value,
        HeaderValue::Value("{$config.region}".into())
    );
    assert_eq!(source.http.headers[1].name, "x-tenant");
    assert_eq!(
        source.http.headers[1].value,
        HeaderValue::Value("{$context.tenant}".into())
    );
    for (name, value) in [
        ("Accept", HeaderValue::Value("text/plain".into())),
        ("x-tenant", HeaderValue::From("x-customer".into())),
        (
            "x-correlation",
            HeaderValue::Value("{$request.headers.'x-correlation-id'->first}".into()),
        ),
        ("x-api-key", HeaderValue::Value("{$env.REPORTS_KEY}".into())),
    ] {
        assert!(http
            .headers
            .iter()
            .any(|header| header.name == name && header.value == value));
    }
    let connect_only = find("reportServiceHealth");
    assert!(connect_only.source.is_none());
    assert_eq!(
        connect_only.errors.as_ref().unwrap().message.as_deref(),
        Some("$.reason")
    );
    assert_eq!(connect_only.selection, "$.healthy");
    assert_eq!(
        connect_only.http.as_ref().unwrap().headers[0].value,
        HeaderValue::Value("application/health+json".into())
    );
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
fn decodes_single_header_object() {
    let sdl = CATALOG.replace(
        r#"headers: [{name: "x-client-id", from: "x-shop-id"}]"#,
        r#"headers: {name: "x-client-id", from: "x-shop-id"}"#,
    );
    assert_ne!(sdl, CATALOG);
    let planner = Planner::new_from_supergraph(&parse_schema(&sdl), Default::default()).unwrap();
    let headers = &planner.connectors.as_ref().unwrap().graphs["CATALOG"].sources["catalog"]
        .http
        .headers;
    assert_eq!(headers.len(), 1);
    assert_eq!(headers[0].name, "x-client-id");
    assert_eq!(headers[0].value, HeaderValue::From("x-shop-id".into()));
}

#[test]
fn malformed_connector_literals_fail_load_with_coordinates() {
    for (valid, invalid, coordinate, reason) in [
        (
            r#"as: "rest", import:"#,
            r#"as: "not-a-namespace", import:"#,
            "schema @link(connect) (catalog)",
            "must be a namespace name",
        ),
        (
            r#"{name: "@connect", as: "@http"}"#,
            r#"{name: "@connect", as: "http"}"#,
            "schema @link(connect) (catalog)",
            "directive import must start with @",
        ),
        (
            r#"import: ["@connect"]"#,
            r#"import: ["@connect", "@connect"]"#,
            "schema @link(connect) (storefront)",
            "duplicate import of @connect",
        ),
        (
            r#"import: ["@connect"]"#,
            r#"import: ["@connect", {name: "@source", as: "@connect"}]"#,
            "schema @link(connect) (storefront)",
            "source and connect must have distinct directive names",
        ),
        (
            "type Observation\n",
            "type Observation @join__directive(graphs: [CATALOG], name: \"rest__source\")\n",
            "Observation @rest__source (catalog)",
            "source must be declared on the schema",
        ),
        (
            "  @link(url: \"https://specs.apollo.dev/connect/v0.3\", for: EXECUTION)",
            "  @link(url: \"https://specs.apollo.dev/connect/v0.3\", for: EXECUTION) @join__directive(graphs: [CATALOG], name: \"http\")",
            "schema @http (catalog)",
            "connect must be declared on a type or field",
        ),
        (
            "  @link(url: \"https://specs.apollo.dev/connect/v0.3\", for: EXECUTION)",
            "  @link(url: \"https://specs.apollo.dev/connect/v0.3\", for: EXECUTION) @join__directive(graphs: [CATALOG], name: \"rest__source\", args: {name: \"catalog\", http: {baseURL: \"https://duplicate.example.com\"}})",
            "schema @rest__source (catalog)",
            "duplicate source catalog",
        ),
        (
            r#"http: {GET: "/observation/{$this.reference}"}, "#,
            "",
            "Observation @http (catalog)",
            "http is required before connect v0.4",
        ),
        (
            r#"path: "$args.path""#,
            r#"path: ["v1"]"#,
            "Query.plants @http (catalog)",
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
            "Query.catalogStatus @connect (MISSING)",
            "unknown graph",
        ),
        (
            r#"source: "catalog", http: {GET: "/plants/{$this.id}/observations"}"#,
            r#"source: "unknown", http: {GET: "/plants/{$this.id}/observations"}"#,
            "Plant.observations",
            "unknown source",
        ),
        (
            r#"graphs: [STATUS], name: "link""#,
            r#"graphs: [MISSING], name: "link""#,
            "schema @link(connect) (MISSING)",
            "unknown graph",
        ),
        (
            "connect/v0.2",
            "connect/v0.5",
            "schema @link(connect) (status)",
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
