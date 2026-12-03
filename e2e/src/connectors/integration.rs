use super::*;

#[ntex::test]
async fn connectors_run_persisted_documents_by_id_without_a_query() {
    let manifest = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        manifest.path(),
        r#"{"stock-v1":"query { stock { title } }"}"#,
    )
    .unwrap();
    let mut server = mockito::Server::new_async().await;
    let router = runtime(
        &server.url(),
        &format!(
            r#"
persisted_documents:
  enabled: true
  require_id: true
  storage:
    type: file
    path: "{}"
  selectors:
    - type: json_path
      path: extensions.persistedQuery.sha256Hash
"#,
            manifest.path().display()
        ),
    )
    .await;
    let stock = server
        .mock(
            "GET",
            "/v1/catalog/stock/default/default?scope=base&scope=source&scope=connector",
        )
        .with_body(r#"[{"id":"3","title":"Iris"}]"#)
        .create_async()
        .await;
    let response = router
        .serv()
        .post("/graphql")
        .send_json(&json!({"extensions":{"persistedQuery":{"sha256Hash":"stock-v1"}}}))
        .await
        .unwrap();
    assert_eq!(
        response.json_body().await,
        sonic_rs::json!({"data":{"stock":[{"title":"Iris"}]}})
    );
    stock.assert_async().await;
}

#[ntex::test]
async fn connectors_send_query_results_over_websocket() {
    use futures::StreamExt;
    use hive_router::executor::executors::{
        graphql_transport_ws::SubscribePayload, websocket_client::WsClient,
    };

    let mut server = mockito::Server::new_async().await;
    let router = runtime(&server.url(), "websocket:\n  enabled: true\n").await;
    let plain = server
        .mock("GET", "/plain/irises")
        .with_body(r#""in bloom""#)
        .create_async()
        .await;
    let mut client = WsClient::new(router.ws().await).init(None).await.unwrap();
    let mut stream = client
        .subscribe(
            SubscribePayload {
                query: r#"{ bloom: plain(id: "irises") }"#.into(),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    let result = stream.next().await.unwrap().unwrap();
    assert!(result.errors.is_none());
    assert_eq!(
        sonic_rs::to_string(&result.data).unwrap(),
        r#"{"bloom":"in bloom"}"#
    );
    assert!(stream.next().await.is_none());
    plain.assert_async().await;
}

#[ntex::test]
async fn connectors_apply_global_demand_control_before_http_dispatch() {
    let mut server = mockito::Server::new_async().await;
    let router = runtime(
        &server.url(),
        r#"
demand_control:
  enabled: true
  operation_cost:
    max: 4
    mode: enforce
    expose_headers:
      estimated: true
      actual: true
  default_list_size:
    all: 4
    subgraphs: { warehouse: 10 }
  subgraphs_budget:
    mode: enforce
    subgraphs: { warehouse: 0 }
"#,
    )
    .await;
    let stock = server
        .mock(
            "GET",
            "/v1/catalog/stock/default/default?scope=base&scope=source&scope=connector",
        )
        .with_body(r#"[{"id":"3","title":"Iris"}]"#)
        .create_async()
        .await;
    let response = router
        .send_graphql_request("{ stock { title } again: stock { title } }", None, None)
        .await;
    assert_eq!(response.headers().get("x-cost-estimated").unwrap(), "8");
    let body = response.json_body().await;
    assert_eq!(
        body["errors"][0]["extensions"]["code"], "COST_ESTIMATED_TOO_EXPENSIVE",
        "{body}"
    );

    let response = router
        .send_graphql_request("{ stock { title } }", None, None)
        .await;
    assert_eq!(response.headers().get("x-cost-estimated").unwrap(), "4");
    assert_eq!(response.headers().get("x-cost-actual").unwrap(), "1");
    assert_eq!(
        response.json_body().await,
        sonic_rs::json!({"data":{"stock":[{"title":"Iris"}]}})
    );
    stock.assert_async().await;
}

#[ntex::test]
async fn connectors_resolve_fields_on_interface_objects() {
    const FIXTURE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../bin/router/src/query_planner/tests/fixtures/connectors/library/supergraph.graphql"
    );
    let mut server = mockito::Server::new_async().await;
    let url = server.url();
    let router = fixture(
        FIXTURE,
        &[
            ("https://library.example.com", &url),
            ("http://catalog.example.com", &url),
        ],
        "",
    )
    .await;
    let shelf = server.mock("POST", "/graphql")
        .with_header("content-type", "application/json")
        .with_body(r#"{"data":{"shelf":[{"__typename":"Map","id":"map"},{"__typename":"Journal","id":"journal"}]}}"#)
        .create_async().await;
    let map = server
        .mock("GET", "/location/map")
        .with_body(r#"{"room":"East"}"#)
        .create_async()
        .await;
    let journal = server
        .mock("GET", "/location/journal")
        .with_body(r#"{"room":"West"}"#)
        .create_async()
        .await;
    let result = router
        .send_graphql_request("{ shelf { __typename id room: location } }", None, None)
        .await
        .json_body()
        .await;
    assert_eq!(
        result,
        sonic_rs::json!({"data":{"shelf":[{"__typename":"Map","id":"map","room":"East"},{"__typename":"Journal","id":"journal","room":"West"}]}})
    );
    for mock in [shelf, map, journal] {
        mock.assert_async().await;
    }
}

#[ntex::test]
async fn connectors_route_progressive_overrides_by_request() {
    const FIXTURE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../bin/router/src/query_planner/tests/fixtures/connectors/override/supergraph.graphql"
    );
    let mut server = mockito::Server::new_async().await;
    let url = server.url();
    let router = fixture(
        FIXTURE,
        &[
            ("https://archive.example.com", &url),
            ("http://documents.example.com", &url),
        ],
        r#"
override_labels:
  archive:
    expression: '.request.headers."x-archive" == "yes"'
headers:
  subgraphs:
    documents:
      request:
        - propagate: { named: x-private }
"#,
    )
    .await;
    let legacy = server
        .mock("POST", "/graphql")
        .match_body(mockito::Matcher::Regex(
            r#""query"\s*:\s*"(?:query[^{"]*)?\{\s*document\s*\{\s*title\s*\}"#.into(),
        ))
        .match_header("x-private", "graphql-only")
        .with_header("content-type", "application/json")
        .with_body(r#"{"data":{"document":{"title":"Draft"}}}"#)
        .create_async()
        .await;
    let entity = server
        .mock("POST", "/graphql")
        .match_body(mockito::Matcher::Regex(
            r#""query"\s*:\s*"(?:query[^{"]*)?\{\s*document\s*\{\s*(?:__typename[\s,]+id|id[\s,]+__typename)\s*\}"#.into(),
        ))
        .match_header("x-private", "graphql-only")
        .with_header("content-type", "application/json")
        .with_body(r#"{"data":{"document":{"__typename":"Document","id":"d1"}}}"#)
        .create_async()
        .await;
    let rest = server
        .mock("GET", "/documents/d1")
        .match_header("x-private", mockito::Matcher::Missing)
        .with_body(r#"{"title":"Published"}"#)
        .create_async()
        .await;
    for (gate, title) in [("no", "Draft"), ("yes", "Published")] {
        let result = router
            .send_graphql_request(
                "{ document { title } }",
                None,
                some_header_map! {
                    http::header::HeaderName::from_static("x-archive") => gate,
                    http::header::HeaderName::from_static("x-private") => "graphql-only"
                },
            )
            .await
            .json_body()
            .await;
        assert_eq!(
            result,
            sonic_rs::json!({"data":{"document":{"title":title}}})
        );
    }
    for mock in [legacy, entity, rest] {
        mock.assert_async().await;
    }
}

#[ntex::test]
async fn connectors_use_original_subgraph_policy_for_mapped_errors() {
    let mut server = mockito::Server::new_async().await;
    let file = supergraph_temp_file_with_subgraphs(RUNTIME_FIXTURE, &server.url());
    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
supergraph:
  source: file
  path: {}
error_masking:
  all:
    enabled: false
  subgraphs:
    warehouse:
      enabled: true
"#,
            file.display()
        ))
        .build()
        .start()
        .await;
    let rest = server
        .mock("GET", "/inspection/abc")
        .with_status(422)
        .with_body(r#"{"detail":"private upstream detail","accepted":false}"#)
        .create_async()
        .await;
    let body = router
        .send_graphql_request(r#"{ report: inspection(id: "abc") }"#, None, None)
        .await
        .json_body()
        .await;
    assert_eq!(body["data"]["report"], sonic_rs::json!(null));
    assert_eq!(body["errors"][0]["message"], "Unexpected error", "{body}");
    assert_eq!(body["errors"][0]["path"], sonic_rs::json!(["report"]));
    assert_eq!(body["errors"][0]["extensions"]["service"], "warehouse");
    assert!(!body.to_string().contains("private upstream detail"));
    rest.assert_async().await;
}
