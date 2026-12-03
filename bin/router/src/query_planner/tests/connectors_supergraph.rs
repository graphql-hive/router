use crate::query_planner::{
    connectors::{
        mapping::{Selection, StringTemplate, Variables},
        ConnectVersion, ConnectorHttpMethod, HeaderValue,
    },
    planner::Planner,
    utils::parsing::parse_schema,
};

use http::HeaderName;
use serde_json::json;
use std::sync::Arc;

mod expansion;

const CATALOG: &str = include_str!("fixtures/connectors/catalog/supergraph.graphql");
const LIBRARY: &str = include_str!("fixtures/connectors/library/supergraph.graphql");
const REPORTS: &str = include_str!("fixtures/connectors/reports/supergraph.graphql");
const INVENTORY: &str = include_str!("fixtures/connectors/inventory/supergraph.graphql");
const NODES: &str = include_str!("fixtures/connectors/nodes/supergraph.graphql");
const BATCH: &str = include_str!("fixtures/connectors/batch/supergraph.graphql");

#[test]
fn plans_interface_entities_and_interface_only_results() {
    use super::testkit::build_query_plan_from_sdl;
    use crate::query_planner::utils::parsing::parse_operation;

    let plan = build_query_plan_from_sdl(
        NODES,
        parse_operation("{ recent { title } nodes { id ... on Film { director } } }"),
        Default::default(),
        Default::default(),
    )
    .unwrap();
    insta::assert_snapshot!(plan);
}

#[test]
fn response_mappings_do_not_contribute_to_entity_keys() {
    use crate::query_planner::connectors::{expand::expand, ConnectorDefinitions, Errors};

    let original = parse_schema(CATALOG);
    let mut definitions = ConnectorDefinitions::from_supergraph(&original)
        .unwrap()
        .unwrap();
    let catalog = definitions.graphs.get_mut("CATALOG").unwrap();
    let version = catalog.version;
    let errors = || Errors {
        message: Some(Selection::parse("$this.description", version).unwrap()),
        extensions: Some(Selection::parse("extra: $this.name", version).unwrap()),
    };
    let is_success = || Some(Selection::parse("$this.name", version).unwrap());
    let source = Arc::get_mut(catalog.sources.get_mut("catalog").unwrap()).unwrap();
    source.errors = Some(errors());
    source.is_success = is_success();
    let connector = catalog
        .connectors
        .iter_mut()
        .find(|connector| connector.position.field_name.as_deref() == Some("observations"))
        .unwrap();
    let connector = Arc::get_mut(connector).unwrap();
    connector.errors = Some(errors());
    connector.is_success = is_success();
    let (_, synthetic) = expand(&original, &definitions).unwrap();
    assert_eq!(
        synthetic["catalog_Plant_observations_0"].key.as_deref(),
        Some("id")
    );
}

#[test]
fn constructing_from_expanded_state_uses_the_provided_state() {
    use crate::query_planner::{
        connectors::{expand::expand, ConnectorDefinitions},
        state::supergraph_state::SupergraphState,
    };

    let original = parse_schema(INVENTORY);
    let definitions = ConnectorDefinitions::from_supergraph(&original)
        .unwrap()
        .unwrap();
    let (expanded, _) = expand(&original, &definitions).unwrap();
    let state = SupergraphState::new(&expanded);
    let planner = Planner::new_from_supergraph_state(state, &original, Default::default()).unwrap();
    assert!(planner
        .supergraph()
        .subgraph_exists_by_name("rest_Query_stock_0"));
}

#[test]
fn expands_join_metadata_without_changing_the_consumer_schema() {
    use crate::query_planner::{connectors::expand::expand, consumer_schema::ConsumerSchema};

    for (name, sdl) in [
        (Some("expanded_catalog"), CATALOG),
        (Some("expanded_inventory"), INVENTORY),
        (Some("expanded_library"), LIBRARY),
        (Some("expanded_reports"), REPORTS),
        (None, NODES),
        (
            None,
            include_str!("fixtures/connectors/namespaces/supergraph.graphql"),
        ),
    ] {
        let original = parse_schema(sdl);
        let planner = Planner::new_from_supergraph(&original, Default::default()).unwrap();
        let (expanded, synthetic) =
            expand(&original, planner.connectors.as_ref().unwrap()).unwrap();
        assert_eq!(
            ConsumerSchema::new_from_supergraph(&expanded, false)
                .document
                .to_string(),
            ConsumerSchema::new_from_supergraph(&original, false)
                .document
                .to_string()
        );
        assert_eq!(&planner.connectors.as_ref().unwrap().synthetic, &synthetic);
        if let Some(name) = name {
            insta::assert_snapshot!(name, expanded.to_string());
        }
    }
}

#[test]
fn opaque_spreads_do_not_make_fields_resolvable() {
    use crate::query_planner::{
        connectors::{expand::expand, ConnectorDefinitions},
        state::supergraph_state::{SubgraphName, SupergraphState},
    };

    let original = parse_schema(INVENTORY);
    let mut definitions = ConnectorDefinitions::from_supergraph(&original)
        .unwrap()
        .unwrap();
    let graph = definitions.graphs.get_mut("REST").unwrap();
    let stock = graph
        .connectors
        .iter_mut()
        .find(|connector| connector.position.field_name.as_deref() == Some("stock"))
        .unwrap();
    Arc::get_mut(stock).unwrap().selection =
        Selection::parse("id ... $args.filter", graph.version).unwrap();
    let (expanded, _) = expand(&original, &definitions).unwrap();
    let state = SupergraphState::new(&expanded);
    let stock = &state.definitions["Stock"];
    let service = &state.subgraphs_state[&SubgraphName("rest_Query_stock_0".into())];
    assert!(stock.fields()["id"]
        .join_field
        .iter()
        .any(|dir| dir.graph_id.as_ref() == Some(&service.graph_id)));
    assert!(!stock.fields()["color"]
        .join_field
        .iter()
        .any(|dir| dir.graph_id.as_ref() == Some(&service.graph_id)));
}

#[test]
fn plans_connector_requirements_and_progressive_override() {
    use super::testkit::build_query_plan_from_sdl;
    use crate::query_planner::{
        graph::edge::PlannerOverrideContext, utils::parsing::parse_operation,
    };

    for (name, percentage) in [
        ("connector_override_active", 0.0),
        ("connector_override_inactive", 90.0),
    ] {
        let plan = build_query_plan_from_sdl(
            INVENTORY,
            parse_operation("{ stock(filter: {color: RED}) { color leadTime } }"),
            PlannerOverrideContext::from_percentage(percentage),
            Default::default(),
        )
        .unwrap();
        insta::assert_snapshot!(name, plan);
    }
}

#[test]
fn plans_connector_path_local_fields() {
    use super::testkit::build_query_plan_from_sdl;
    use crate::query_planner::utils::parsing::parse_operation;

    let plan = build_query_plan_from_sdl(
        INVENTORY,
        parse_operation("{ compareStock { early { color } late { id } } }"),
        Default::default(),
        Default::default(),
    )
    .unwrap();
    insta::assert_snapshot!(plan);
    assert!(build_query_plan_from_sdl(
        INVENTORY,
        parse_operation("{ compareStock { late { color } } }"),
        Default::default(),
        Default::default()
    )
    .is_err());
    assert!(build_query_plan_from_sdl(
        INVENTORY,
        parse_operation("{ stock { visible } }"),
        Default::default(),
        Default::default()
    )
    .is_err());
}

#[test]
fn plans_connector_defer() {
    use super::testkit::plan_with_defer;
    use crate::query_planner::{
        planner::plan_nodes::defer::defer_display_plan, utils::parsing::parse_operation,
    };

    let options = crate::query_planner::planner::QueryPlannerOptions {
        defer: true,
        ..Default::default()
    };
    let planner = Planner::new_from_supergraph(&parse_schema(CATALOG), options.clone()).unwrap();
    let (plan, deferred) = plan_with_defer(
        CATALOG,
        parse_operation(
            "{ plants { name ... @defer(label: \"observations\") { observations { key: reference notes } } } }",
        ),
        Default::default(),
        options,
    )
    .unwrap();
    let plan = defer_display_plan(
        &plan.into_executable(planner.supergraph()),
        &deferred.unwrap().layout,
    );
    insta::assert_snapshot!(plan);
}

#[test]
fn derives_nested_composite_batch_key() {
    let planner = Planner::new_from_supergraph(&parse_schema(BATCH), Default::default()).unwrap();
    let connector = &planner.connectors.as_ref().unwrap().synthetic["parcels_Parcel_0"];
    assert_eq!(connector.batch_key, [vec!["code"], vec!["depot", "region"]]);
}

#[test]
fn plans_connector_fixtures() {
    use super::testkit::build_query_plan_from_sdl;
    use crate::query_planner::utils::parsing::parse_operation;

    for (name, sdl, query) in [
        ("connector_virtual_entity_field", INVENTORY, "{ stock { available } }"),
        ("connector_graphql_provides_and_requires", INVENTORY, "{ stockById(id: \"one\") { color visible } stock { color } }"),
        ("connector_multiple_roots_and_aliases", REPORTS, "{ reportTitle first: reportText(id: \"1\") second: reportText(id: \"2\") reportServiceHealth }"),
        ("connector_list_entity_and_nested_batch", CATALOG, "{ plants { name description observations { notes } } }"),
        ("connector_nested_composite_batch", BATCH, "{ a: parcels { first: location } b: parcels { second: location } }"),
        ("connector_mutation_order", CATALOG, "mutation { recordObservation(plant: \"1\", notes: \"new\") { notes } clearHealth }"),
        ("connector_interface_object", LIBRARY, "{ shelf { id inStock ... on Map { scale } } }"),
        ("connector_interface_object_field", LIBRARY, "{ shelf { __typename id room: location } }"),
        ("connector_abstract_entity_aliases", NODES, "{ recent { kind: __typename headline: title } screenings { kind: __typename filmmaker: director } }"),
        ("connector_abstract_results", LIBRARY, "{ find(q: \"x\") { ... on Collection { label } ... on Librarian { displayName } } directoryEntries { id ... on PublicEntry { title } ... on StaffEntry { department } } }"),
        ("connector_virtual_root", LIBRARY, "{ circulationVersion }"),
        ("connector_namespaces", include_str!("fixtures/connectors/namespaces/supergraph.graphql"), "{ latestAlert forecast(city: \"x\") }"),
    ] {
        let plan = build_query_plan_from_sdl(sdl, parse_operation(query), Default::default(), Default::default()).unwrap();
        insta::assert_snapshot!(name, plan);
    }
}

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
        assert_eq!(
            connector.http.as_ref().unwrap().url,
            StringTemplate::parse(url, graph.version).unwrap()
        );
    }
}

#[test]
fn decodes_composed_connectors_by_graph_and_coordinate() {
    let planner = Planner::new_from_supergraph(&parse_schema(CATALOG), Default::default()).unwrap();
    let connectors = planner.connectors.as_ref().unwrap();
    let catalog = &connectors.graphs["CATALOG"];
    let mapping = |value| Selection::parse(value, catalog.version).unwrap();
    let template = |value| StringTemplate::parse(value, catalog.version).unwrap();
    assert_eq!(catalog.subgraph, "catalog");
    assert_eq!(catalog.version, ConnectVersion::V0_3);
    let storefront = &connectors.graphs["STOREFRONT"];
    assert_eq!(storefront.version, ConnectVersion::V0_2);
    let status = &connectors.graphs["STATUS"];
    assert_eq!(status.version, ConnectVersion::V0_2);
    assert_eq!(
        status.sources["catalog"].http.base_url,
        StringTemplate::parse("https://status.example.com", status.version).unwrap()
    );

    let source = &catalog.sources["catalog"];
    assert_eq!(
        source.http.base_url,
        template("https://catalog.example.com/store?region=eu")
    );
    assert_eq!(source.http.path, Some(mapping("$config.apiPath")));
    assert_eq!(
        source.http.query_params,
        Some(mapping("locale: $config.locale"))
    );
    assert_eq!(source.http.headers[0].name, "x-client-id");
    assert_eq!(
        source.http.headers[0].value,
        HeaderValue::From(HeaderName::from_static("x-shop-id"))
    );
    assert_eq!(source.is_success, Some(mapping("$status->lt(400)")));
    let errors = source.errors.as_ref().unwrap();
    assert_eq!(errors.message, Some(mapping("$.error.detail")));
    assert_eq!(errors.extensions, Some(mapping("upstreamCode: error.code")));

    let find = |ty, field| {
        catalog
            .connectors
            .iter()
            .find(|c| c.position.type_name == ty && c.position.field_name.as_deref() == field)
            .unwrap()
    };
    let plants = find("Query", Some("plants"));
    assert_eq!(plants.selection, mapping("$.items { id: sku name: label }"));
    let http = plants.http.as_ref().unwrap();
    assert_eq!(http.method, ConnectorHttpMethod::Get);
    assert_eq!(http.url, template("/plants?order=name"));
    assert_eq!(http.path, Some(mapping("$args.path")));
    assert_eq!(http.query_params, Some(mapping("limit: $args.limit")));
    let entity = find("Query", Some("plant"));
    assert!(entity.entity);
    assert_eq!(entity.id.as_deref(), Some("plantBySku"));
    assert_eq!(entity.source.as_deref(), Some("catalog"));
    assert_eq!(
        entity.http.as_ref().unwrap().headers[0].value,
        HeaderValue::Value(template("{$env.CATALOG_TOKEN}"))
    );
    assert_eq!(
        find("Plant", Some("observations"))
            .http
            .as_ref()
            .unwrap()
            .url,
        template("/plants/{$this.id}/observations")
    );
    let batch = catalog
        .connectors
        .iter()
        .find(|c| c.position.type_name == "Observation" && c.batch.is_some())
        .unwrap();
    assert_eq!(batch.position.field_name, None);
    assert_eq!(batch.batch.as_ref().unwrap().max_size, Some(25));
    assert_eq!(
        batch.http.as_ref().unwrap().query_params,
        Some(mapping("id: $batch.id"))
    );

    let mutation = find("Mutation", Some("recordObservation"));
    assert_eq!(mutation.is_success, Some(mapping("$status->eq(201)")));
    assert_eq!(
        mutation.errors.as_ref().unwrap().message,
        Some(mapping("$.detail"))
    );
    let http = mutation.http.as_ref().unwrap();
    assert_eq!(http.method, ConnectorHttpMethod::Post);
    assert_eq!(
        http.body,
        Some(mapping("sku: $args.plant notes: $args.notes"))
    );

    assert_eq!(
        http.headers[0].value,
        HeaderValue::Value(template("application/x-www-form-urlencoded"))
    );
    assert_eq!(find("Query", Some("catalogStatus")).selection, mapping("$"));
    let clear_health = status
        .connectors
        .iter()
        .find(|c| c.position.field_name.as_deref() == Some("clearHealth"))
        .unwrap();
    let http = clear_health.http.as_ref().unwrap();
    assert_eq!(http.method, ConnectorHttpMethod::Delete);
    assert_eq!(http.body, None);
    assert_eq!(
        clear_health.selection,
        Selection::parse("$(true)", status.version).unwrap()
    );
    assert!(storefront
        .connectors
        .iter()
        .any(|c| c.position.field_name.as_deref() == Some("catalogStatus")));
    assert!(!planner
        .supergraph()
        .subgraph_endpoint_map
        .contains_key("catalog"));
    assert_eq!(
        connectors.synthetic["catalog_Query_plant_0"].origin_name,
        "catalog"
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
    assert_eq!(
        publication.selection,
        Selection::parse("id inStock: available", directory.version).unwrap()
    );
    assert_eq!(
        publication.http.as_ref().unwrap().url,
        StringTemplate::parse("/circulation/{$this.id}", directory.version).unwrap()
    );
    let virtual_connector = directory
        .connectors
        .iter()
        .find(|c| c.position.field_name.as_deref() == Some("circulationVersion"))
        .unwrap();
    assert!(virtual_connector.http.is_none());
    assert_eq!(
        virtual_connector
            .selection
            .apply(&json!(null), &Variables::default()),
        (Some(json!("v1")), vec![])
    );
    let search = &connectors.graphs["SEARCH"];
    let collection = json!({"category": "collection", "id": "c", "title": "Plants"});
    let librarian = json!({"category": "staff", "id": "s", "name": "Ellis"});
    let public = json!({"category": "public", "id": "p", "title": "Secretary"});
    let staff = json!({"category": "staff", "id": "t", "department": "Archives"});
    for (field, url, input, expected) in [
        (
            "find",
            "/find",
            json!({"matches": [collection, librarian]}),
            json!([{"__typename": "Collection", "id": "c", "label": "Plants"}, {"__typename": "Librarian", "id": "s", "displayName": "Ellis"}]),
        ),
        (
            "directoryEntries",
            "/entries",
            json!([public, staff]),
            json!([{"__typename": "PublicEntry", "id": "p", "title": "Secretary"}, {"__typename": "StaffEntry", "id": "t", "department": "Archives"}]),
        ),
    ] {
        let connector = search
            .connectors
            .iter()
            .find(|c| c.position.field_name.as_deref() == Some(field))
            .unwrap();
        assert_eq!(
            connector.http.as_ref().unwrap().url,
            StringTemplate::parse(url, search.version).unwrap()
        );
        assert_eq!(
            connector.selection.apply(&input, &Variables::default()),
            (Some(expected), vec![])
        );
    }
    assert!(!connectors.graphs.contains_key("CATALOG"));
}

#[test]
fn decodes_report_error_scopes_and_header_overrides() {
    let planner = Planner::new_from_supergraph(&parse_schema(REPORTS), Default::default()).unwrap();
    let reports = &planner.connectors.as_ref().unwrap().graphs["REPORTS"];
    let mapping = |value| Selection::parse(value, reports.version).unwrap();
    let template = |value| StringTemplate::parse(value, reports.version).unwrap();
    let source = &reports.sources["reports"];
    let source_errors = source.errors.as_ref().unwrap();
    assert_eq!(source_errors.message, Some(mapping("$.problem.title")));
    assert_eq!(
        source_errors.extensions,
        Some(mapping("region: $config.region"))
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
    assert_eq!(field_errors.message, Some(mapping("$.problem.detail")));
    assert_eq!(
        field_errors.extensions,
        Some(mapping("statusCode: $status"))
    );
    let http = both.http.as_ref().unwrap();
    assert_eq!(http.url, template("/reports/{$args.id}/text"));
    assert_eq!(both.selection, mapping("$"));
    assert_eq!(source.http.headers[0].name, "x-region");
    assert_eq!(
        source.http.headers[0].value,
        HeaderValue::Value(template("{$config.region}"))
    );
    assert_eq!(source.http.headers[1].name, "x-tenant");
    assert_eq!(
        source.http.headers[1].value,
        HeaderValue::Value(template("{$context.tenant}"))
    );
    for (name, value) in [
        ("accept", HeaderValue::Value(template("text/plain"))),
        (
            "x-tenant",
            HeaderValue::From(HeaderName::from_static("x-customer")),
        ),
        (
            "x-correlation",
            HeaderValue::Value(template("{$request.headers.'x-correlation-id'->first}")),
        ),
        (
            "x-api-key",
            HeaderValue::Value(template("{$env.REPORTS_KEY}")),
        ),
    ] {
        assert!(http
            .headers
            .iter()
            .any(|header| header.name == name && header.value == value));
    }
    let connect_only = find("reportServiceHealth");
    assert!(connect_only.source.is_none());
    assert_eq!(
        connect_only.errors.as_ref().unwrap().message,
        Some(mapping("$.reason"))
    );
    assert_eq!(connect_only.selection, mapping("$.healthy"));
    assert_eq!(
        connect_only.http.as_ref().unwrap().headers[0].value,
        HeaderValue::Value(template("application/health+json"))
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
    assert!(type_connectors.iter().any(|c| c.http.as_ref().unwrap().url
        == StringTemplate::parse("/observation/{$this.reference}", ConnectVersion::V0_3).unwrap()));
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
    assert_eq!(
        headers[0].value,
        HeaderValue::From(HeaderName::from_static("x-shop-id"))
    );
}

#[test]
fn invalid_mapping_expressions_fail_load_with_coordinate_and_argument() {
    for (original, invalid, coordinate, argument) in [
        (
            "$.items { id: sku name: label }",
            "$args.ids[0]",
            "Query.plants @http (catalog)",
            "selection",
        ),
        (
            "/plants?order=name",
            "/plants/{$args.limit",
            "Query.plants @http (catalog)",
            "http.GET",
        ),
        (
            "$config.apiPath",
            "$config.apiPath --- 'v1'",
            "schema @rest__source (catalog)",
            "http.path",
        ),
        (
            "limit: $args.limit",
            "limit: $args.limit | 10",
            "Query.plants @http (catalog)",
            "http.queryParams",
        ),
        (
            "sku: $args.plant notes: $args.notes",
            "sku: $.plant[0]",
            "Mutation.recordObservation @http (catalog)",
            "http.body",
        ),
        (
            "{$env.CATALOG_TOKEN}",
            "{$env.CATALOG_TOKEN->default()}",
            "Query.plant @http (catalog)",
            "headers[0].value",
        ),
        (
            "https://catalog.example.com/store?region=eu",
            "https://catalog.example.com/{$config.site",
            "schema @rest__source (catalog)",
            "http.baseURL",
        ),
        (
            "$.error.detail",
            "$.error.detail > reason",
            "schema @rest__source (catalog)",
            "errors.message",
        ),
        (
            "upstreamCode: error.code",
            "upstreamCode: error.code[0]",
            "schema @rest__source (catalog)",
            "errors.extensions",
        ),
        (
            "$status->eq(201)",
            "$status->eq(201: true)",
            "Mutation.recordObservation @http (catalog)",
            "isSuccess",
        ),
    ] {
        let sdl = CATALOG.replace(original, invalid);
        assert_ne!(sdl, CATALOG, "{argument}");
        let error = Planner::new_from_supergraph(&parse_schema(&sdl), Default::default())
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains(coordinate), "{error}");
        assert!(error.contains(argument), "{error}");
        assert!(error.contains("byte"), "{error}");
    }
}

#[test]
fn validates_connector_urls_at_load() {
    let base = "https://catalog.example.com/store?region=eu";
    let sdl = |before: &str, after: &str| {
        assert!(CATALOG.contains(before));
        parse_schema(&CATALOG.replace(before, after))
    };
    for base_url in [
        "{$env.BASE_URL}",
        "https://{$env.host}:{$config.port}/store",
        "https://catalog.example.com/@store?user=@warehouse",
        "https://user@catalog.example.com",
        "https://user@{$env.host}/store",
    ] {
        Planner::new_from_supergraph(&sdl(base, base_url), Default::default()).unwrap();
    }
    Planner::new_from_supergraph(
        &sdl(
            "https://catalog.example.com/status",
            "https://user@catalog.example.com/status",
        ),
        Default::default(),
    )
    .unwrap();
    for (before, after, coordinate, reason) in [
        (
            base,
            "https://{$args.host}/store",
            "schema @rest__source (catalog)",
            "$config and $env",
        ),
        (
            base,
            "ftp://catalog.example.com",
            "schema @rest__source (catalog)",
            "HTTP(S)",
        ),
        (
            base,
            "https://catalog.example.com/%2E./store",
            "schema @rest__source (catalog)",
            "dot segments",
        ),
        (
            "/plants?order=name",
            "https://other.example.com/plants",
            "Query.plants @http (catalog)",
            "relative",
        ),
        (
            "/plants?order=name",
            "/plants/../observations",
            "Query.plants @http (catalog)",
            "dot segments",
        ),
        (
            "https://catalog.example.com/status",
            "https://{$env.host}/status",
            "Query.catalogStatus @http (catalog)",
            "static",
        ),
    ] {
        let error = Planner::new_from_supergraph(&sdl(before, after), Default::default())
            .err()
            .expect(after)
            .to_string();
        assert!(
            error.contains(coordinate) && error.contains(reason),
            "{error}"
        );
    }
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
        (
            r#"name: "x-client-id", from: "x-shop-id""#,
            r#"name: "CoNnEcTiOn", value: "close""#,
            "schema @rest__source (catalog)",
            "reserved",
        ),
        (
            r#"name: "x-client-id", from: "x-shop-id""#,
            r#"name: "content-type", from: "x-shop-id""#,
            "schema @rest__source (catalog)",
            "does not support from",
        ),
        (
            r#"name: "x-client-id", from: "x-shop-id""#,
            r#"name: "accept", from: "x-shop-id""#,
            "schema @rest__source (catalog)",
            "does not support from",
        ),
        (
            r#"name: "x-client-id", from: "x-shop-id""#,
            r#"name: "host", from: "x-shop-id""#,
            "schema @rest__source (catalog)",
            "does not support from",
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
