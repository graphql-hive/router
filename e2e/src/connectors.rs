use crate::testkit::{
    some_header_map, stdout::CaptureStdoutExt, supergraph_temp_file_with_subgraphs,
    ClientResponseExt, Started, TestRouter, TestSubgraphs,
};
use serde_json::{json, Value};

mod budget;
mod context;
mod headers;
mod integration;
mod reload;
mod telemetry;
mod transport;

const RUNTIME_FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql"
);

const CATALOG_FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../bin/router/src/query_planner/tests/fixtures/connectors/catalog/supergraph.graphql"
);

const BATCH_FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../bin/router/src/query_planner/tests/fixtures/connectors/batch/supergraph.graphql"
);

async fn runtime(upstream: &str, config: &str) -> TestRouter<Started> {
    let file = supergraph_temp_file_with_subgraphs(RUNTIME_FIXTURE, upstream);
    start_router(&file, config).await
}

async fn fixture(path: &str, replacements: &[(&str, &str)], config: &str) -> TestRouter<Started> {
    let mut schema = std::fs::read_to_string(path).unwrap();
    for (from, to) in replacements {
        schema = schema.replace(from, to);
    }
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), schema).unwrap();
    start_router(file.path(), config).await
}

async fn start_router(path: &std::path::Path, config: &str) -> TestRouter<Started> {
    TestRouter::builder()
        .inline_config(format!(
            "supergraph:\n  source: file\n  path: {}\nerror_masking:\n  all:\n    enabled: false\n{config}",
            path.display()
        ))
        .build()
        .start()
        .await
}

#[ntex::test]
async fn connectors_root_aliases_projection_and_header_isolation() {
    let mut server = mockito::Server::new_async().await;
    let router = runtime(
        &server.url(),
        "headers:\n  all:\n    request:\n      - propagate:\n          named: x-confidential\n",
    )
    .await;
    let first = server.mock("GET", "/v1/catalog/stock/a%2Fb%3F%23%252F%C3%A9/a%2Fb%3F%23%252F%C3%A9?scope=base&scope=source&scope=connector&label=a%26b%3Dc&label=")
        .match_header("x-confidential", mockito::Matcher::Missing)
        .match_header("x-track", "trace")
        .match_header("x-shared", "warehouse")
        .match_header("content-type", mockito::Matcher::Missing)
        .with_header("x-origin", "bin-1")
        .with_body(r#"[{"id":"1","title":"Rose"},{"id":"2","title":"Tulip"}]"#)
        .create_async().await;
    let default_arg = server
        .mock(
            "GET",
            "/v1/catalog/stock/default/default?scope=base&scope=source&scope=connector",
        )
        .with_body(r#"[{"id":"3","title":"Iris"}]"#)
        .create_async()
        .await;
    let response = router
        .send_graphql_request(
            r#"
        query Pick($show: Boolean!) {
          one: stock(id: "a/b?#%2Fé", labels: ["a&b=c", null]) { ...Names origin track kind: __typename }
          two: stock { id ... on Stock { title @include(if: $show) } }
          local(value: "done")
        }
        fragment Names on Stock { name: title }
    "#,
            Some(sonic_rs::json!({"show": false})),
            some_header_map! {
                http::header::HeaderName::from_static("x-client-track") => "trace",
                http::header::HeaderName::from_static("x-confidential") => "private"
            },
        )
        .await
        .json_body()
        .await;
    assert_eq!(
        response,
        sonic_rs::json!({"data": {
            "one": [{"name":"Rose","origin":"bin-1","track":"trace","kind":"Stock"},{"name":"Tulip","origin":"bin-1","track":"trace","kind":"Stock"}],
            "two": [{"id":"3"}], "local":"done"
        }})
    );
    first.assert_async().await;
    default_arg.assert_async().await;
}

#[ntex::test]
async fn connectors_override_source_url_and_supply_mapping_inputs() {
    let mut server = mockito::Server::new_async().await;
    let upstream = server.url();
    let router = runtime(
        "http://127.0.0.1:1",
        &format!(
            r#"
connectors:
  sources:
    warehouse.warehouse:
      override_url: {upstream}/override?scope=override
      "$config":
        version: v3
        token: {{ from_env: HIVE_CONNECTOR_TEST_ABSENT, default: config-token }}
        enabled: true
        items: [1, null, {{flag: false}}]
"#
        ),
    )
    .await;
    let request = server
        .mock(
            "GET",
            "/override/catalog/inputs/v3?scope=override&scope=source",
        )
        .match_header("x-token", "config-token")
        .match_header("x-shared", "warehouse")
        .with_body("{}")
        .create_async()
        .await;
    let response = router
        .serv()
        .post(router.graphql_path())
        .header("content-type", "application/json")
        .header("accept", "application/graphql-response+json")
        .header("x-input", "one")
        .header("x-input", "two")
        .send_json(&json!({"query": "{ sourceInputs unsetVariables }"}))
        .await
        .unwrap()
        .json_body()
        .await;
    let response: Value = serde_json::from_str(&response.to_string()).unwrap();
    assert_eq!(response["data"]["unsetVariables"], "[{},{},{}]");
    let inputs: Value =
        serde_json::from_str(response["data"]["sourceInputs"].as_str().unwrap()).unwrap();
    assert_eq!(
        inputs,
        json!({"enabled":true,"items":[1,null,{"flag":false}],"region":std::env::var("HOME").unwrap(),"request":["one","two"]})
    );
    request.assert_async().await;
}

#[ntex::test]
async fn connectors_share_source_budget_across_fetches_but_not_operations() {
    let mut server = mockito::Server::new_async().await;
    let router = runtime(
        &server.url(),
        r#"
connectors:
  max_requests_per_operation_per_source: 0
  sources:
    warehouse.warehouse:
      max_requests_per_operation: 1
traffic_shaping:
  router:
    dedupe: { enabled: false }
"#,
    )
    .await;
    let admitted = server
        .mock(
            "POST",
            mockito::Matcher::Regex("^/v1/catalog/(update|submit)".into()),
        )
        .with_body(r#""stored""#)
        .expect(2)
        .create_async()
        .await;
    let denied = server
        .mock("GET", "/plain/denied")
        .expect(0)
        .create_async()
        .await;
    for _ in 0..2 {
        let response = router.send_graphql_request(
            r#"mutation { a: update(id: "first") b: update(id: "second") c: submit(id: "third") }"#,
            None, None,
        ).await.json_body().await;
        let response: Value = serde_json::from_str(&response.to_string()).unwrap();
        let errors = response["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 2, "{response}");
        assert!(
            errors
                .iter()
                .all(|error| error["extensions"]["code"] == "REQUEST_LIMIT_EXCEEDED"),
            "{response}"
        );
        assert_eq!(
            response["data"],
            json!({"a": "stored", "b": null, "c": null})
        );
    }
    let response = router
        .send_graphql_request(
            r#"{ plain(id: "denied") local(value: "virtual") }"#,
            None,
            None,
        )
        .await
        .json_body()
        .await;
    let response: Value = serde_json::from_str(&response.to_string()).unwrap();
    assert_eq!(response["data"], json!({"plain": null, "local": "virtual"}));
    assert_eq!(
        response["errors"][0]["extensions"]["code"],
        "REQUEST_LIMIT_EXCEEDED"
    );
    admitted.assert_async().await;
    denied.assert_async().await;
}

#[ntex::test]
async fn connectors_negotiate_and_decode_compressed_responses() {
    use std::io::Write;

    let mut server = mockito::Server::new_async().await;
    let router = runtime(&server.url(), "").await;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(br#""compressed""#).unwrap();
    let compressed = server
        .mock("GET", "/plain/gzip")
        .match_header("accept-encoding", "gzip, deflate, br, zstd")
        .with_header("content-encoding", "gzip")
        .with_body(encoder.finish().unwrap())
        .create_async()
        .await;
    let invalid = server
        .mock("GET", "/plain/invalid-gzip")
        .with_header("content-encoding", "gzip")
        .with_body(r#""uncompressed""#)
        .create_async()
        .await;
    let response = router
        .send_graphql_request(
            r#"{ decoded: plain(id: "gzip") invalid: plain(id: "invalid-gzip") }"#,
            None,
            None,
        )
        .await
        .json_body()
        .await;
    let response: Value = serde_json::from_str(&response.to_string()).unwrap();
    assert_eq!(
        response["data"],
        json!({"decoded":"compressed", "invalid":null})
    );
    let errors = response["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["path"], json!(["invalid"]));
    assert_eq!(
        errors[0]["extensions"]["code"],
        "CONNECTOR_RESPONSE_INVALID"
    );
    assert_eq!(errors[0]["extensions"]["http"]["status"], 200);
    compressed.assert_async().await;
    invalid.assert_async().await;
}

#[ntex::test]
async fn connectors_response_formats_and_per_alias_errors() {
    let mut server = mockito::Server::new_async().await;
    let router = runtime(&server.url(), "").await;
    for (path, status, content_type, body) in [
        ("/plain/empty", 204, "application/json", &b""[..]),
        (
            "/plain/text",
            200,
            "text/plain; charset=windows-1252",
            &b"caf\xe9"[..],
        ),
        ("/plain/unknown", 200, "application/xml", &b"<message/>"[..]),
        ("/plain/default", 500, "application/json", &b"{}"[..]),
        ("/plain/invalid", 200, "application/json", &b"invalid"[..]),
        (
            "/v1/catalog/stock/default/default?scope=base&scope=source&scope=connector",
            201,
            "application/json",
            &br#"{"detail":"Warehouse unavailable"}"#[..],
        ),
        (
            "/v1/catalog/verdict/ok?scope=base&scope=source",
            404,
            "application/result+json",
            &br#""accepted""#[..],
        ),
        (
            "/v1/catalog/verdict/bad?scope=base&scope=source",
            422,
            "application/json",
            &br#"{"title":"Invalid stock","detail":"not found"}"#[..],
        ),
    ] {
        server
            .mock("GET", path)
            .with_status(status)
            .with_header("content-type", content_type)
            .with_body(body)
            .create_async()
            .await;
    }
    let response = router
        .send_graphql_request(
            r#"{
        empty: plain(id: "empty") text: plain(id: "text") unknown: plain(id: "unknown")
        failure: plain(id: "default") ok: verdict(id: "ok") bad: verdict(id: "bad")
        source: stock { id } invalid: plain(id: "invalid")
    }"#,
            None,
            None,
        )
        .await
        .json_body()
        .await;
    let response: Value = serde_json::from_str(&response.to_string()).unwrap();
    assert_eq!(
        response["data"],
        json!({"empty":null,"text":"café","unknown":null,"failure":null,"ok":"accepted","bad":null,"source":null,"invalid":null})
    );
    let errors = response["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 4, "{response}");
    let source = errors
        .iter()
        .find(|err| err["path"] == json!(["source"]))
        .unwrap();
    assert_eq!(source["message"], "Warehouse unavailable");
    assert_eq!(source["extensions"]["info"], json!({"region":"west"}));
    assert_eq!(source["extensions"]["http"]["status"], 201);
    let invalid = errors
        .iter()
        .find(|err| err["path"] == json!(["invalid"]))
        .unwrap();
    assert_eq!(invalid["extensions"]["code"], "CONNECTOR_RESPONSE_INVALID");
    let bad = errors
        .iter()
        .find(|err| err["path"] == json!(["bad"]))
        .unwrap();
    assert_eq!(bad["message"], "Invalid stock");
    assert_eq!(bad["extensions"]["code"], "STOCK_ERROR");
    assert_eq!(bad["extensions"]["http"]["status"], 422);
    assert_eq!(bad["extensions"]["service"], "warehouse");
    assert_eq!(
        bad["extensions"]["connector"]["coordinate"],
        "warehouse:Query.verdict[0]"
    );
    assert_eq!(
        bad["extensions"]["info"],
        json!({"region":"west","reason":"not found"})
    );
    let failure = errors
        .iter()
        .find(|err| err["path"] == json!(["failure"]))
        .unwrap();
    assert_eq!(failure["message"], "Request failed");
    assert_eq!(failure["extensions"]["code"], "CONNECTOR_FETCH");
    assert!(!response.to_string().contains(&server.url()));
}

#[ntex::test]
async fn connectors_map_sourceless_errors_and_non_boolean_success() {
    let mut server = mockito::Server::new_async().await;
    let router = runtime(&server.url(), "").await;
    let denied = server
        .mock("GET", "/inspection/denied")
        .with_status(403)
        .with_body(r#"{"accepted": false, "detail": "Inspection denied"}"#)
        .create_async()
        .await;
    let ambiguous = server
        .mock("GET", "/inspection/ambiguous")
        .with_status(200)
        .with_body(r#"{"accepted": "yes", "answer": "not a boolean", "detail": "Invalid verdict"}"#)
        .create_async()
        .await;
    let response = router
        .send_graphql_request(
            r#"{
        denied: inspection(id: "denied")
        ambiguous: inspection(id: "ambiguous")
        unsetVariables
    }"#,
            None,
            None,
        )
        .await
        .json_body()
        .await;
    let response: Value = serde_json::from_str(&response.to_string()).unwrap();
    assert_eq!(
        response["data"],
        json!({"denied":null,"ambiguous":null,"unsetVariables":"[{},{},{}]"})
    );
    let errors = response["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 2, "{response}");
    for (alias, message, status) in [
        ("denied", "Inspection denied", 403),
        ("ambiguous", "Invalid verdict", 200),
    ] {
        let error = errors
            .iter()
            .find(|error| error["path"] == json!([alias]))
            .unwrap();
        assert_eq!(error["message"], message);
        assert_eq!(error["extensions"]["code"], "INSPECTION_FAILED");
        assert_eq!(error["extensions"]["http"]["status"], status);
        assert_eq!(
            error["extensions"]["connector"]["coordinate"],
            "warehouse:Query.inspection[0]"
        );
    }
    denied.assert_async().await;
    ambiguous.assert_async().await;
}

#[ntex::test]
async fn connectors_entity_keys_and_field_calls_by_list_item() {
    let mut server = mockito::Server::new_async().await;
    let router = fixture(
        CATALOG_FIXTURE,
        &[("https://catalog.example.com", &server.url())],
        "",
    )
    .await;
    let plants = server.mock("GET", "/store/plants?region=eu&order=name&limit=10")
        .with_body(r#"{"items":[{"sku":"rose","label":"Rose"},{"sku":"iris","label":"Iris"},{"sku":"iris","label":"Iris"}]}"#)
        .create_async().await;
    let rose = server
        .mock("GET", "/store/plants/rose?region=eu")
        .with_body(r#"{"sku":"rose","description":"Thorns"}"#)
        .create_async()
        .await;
    let iris = server
        .mock("GET", "/store/plants/iris?region=eu")
        .with_status(404)
        .with_body(r#"{"error":{"detail":"No description"}}"#)
        .create_async()
        .await;
    let rose_observations = server
        .mock("GET", "/store/plants/rose/observations?region=eu")
        .with_body(r#"[{"id":"o1"},{"id":"o2"}]"#)
        .create_async()
        .await;
    let iris_observations = server
        .mock("GET", "/store/plants/iris/observations?region=eu")
        .with_body("[]")
        .create_async()
        .await;
    let body = router
        .send_graphql_request(
            "{ garden: plants { id details: description visits: observations { id } } }",
            None,
            None,
        )
        .await
        .json_body()
        .await;
    let body: Value = serde_json::from_str(&body.to_string()).unwrap();
    assert_eq!(
        body["data"],
        json!({"garden":[
            {"id":"rose","details":"Thorns","visits":[{"id":"o1"},{"id":"o2"}]},
            {"id":"iris","details":null,"visits":[]},
            {"id":"iris","details":null,"visits":[]}
        ]}),
        "{body}"
    );
    let errors = body["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 2, "{body}");
    for (error, index) in errors.iter().zip([1, 2]) {
        assert_eq!(error["path"], json!(["garden", index]));
        assert_eq!(error["message"], "No description");
        assert_eq!(
            error["extensions"]["connector"]["coordinate"],
            "catalog:Query.plant[0]"
        );
    }
    for mock in [plants, rose, iris, rose_observations, iris_observations] {
        mock.assert_async().await;
    }
}

#[ntex::test]
async fn connectors_batch_chunks_unique_keys_and_nulls_omissions() {
    let mut server = mockito::Server::new_async().await;
    let router = fixture(
        CATALOG_FIXTURE,
        &[("https://catalog.example.com", &server.url())],
        "",
    )
    .await;
    let plants = server
        .mock("GET", "/store/plants?region=eu&order=name&limit=10")
        .with_body(r#"{"items":[{"sku":"rose","label":"Rose"}]}"#)
        .create_async()
        .await;
    let ids = (1..=26).chain([1, 2, 26]).collect::<Vec<_>>();
    let visits = server
        .mock("GET", "/store/plants/rose/observations?region=eu")
        .with_body(
            json!(ids
                .iter()
                .map(|id| json!({"id": id.to_string()}))
                .collect::<Vec<_>>())
            .to_string(),
        )
        .create_async()
        .await;
    let first_query = (1..=25).map(|id| format!("&id={id}")).collect::<String>();
    let first = server
        .mock(
            "GET",
            format!("/store/observations?region=eu{first_query}").as_str(),
        )
        .with_body(
            json!((1..=25)
                .rev()
                .filter(|&id| id != 2)
                .map(|id| json!({"id": id.to_string(), "notes": format!("note {id}")}))
                .collect::<Vec<_>>())
            .to_string(),
        )
        .create_async()
        .await;
    let second = server
        .mock("GET", "/store/observations?region=eu&id=26")
        .with_body(r#"[{"id":"unrequested","notes":"ignore"},{"id":"26","notes":"note 26"}]"#)
        .create_async()
        .await;
    let body = router
        .send_graphql_request(
            "{ plants { visits: observations { id note: notes } } }",
            None,
            None,
        )
        .await
        .json_body()
        .await;
    let body: Value = serde_json::from_str(&body.to_string()).unwrap();
    assert_eq!(
        body["data"]["plants"][0]["visits"],
        json!(ids
            .iter()
            .map(|id| json!({
                "id": id.to_string(), "note": (*id != 2).then(|| format!("note {id}")),
            }))
            .collect::<Vec<_>>()),
        "{body}"
    );
    assert!(body.get("errors").is_none(), "{body}");
    for mock in [plants, visits, first, second] {
        mock.assert_async().await;
    }
}

#[ntex::test]
async fn connectors_batch_dedupes_nested_composite_keys_across_entity_aliases() {
    let mut server = mockito::Server::new_async().await;
    let file = supergraph_temp_file_with_subgraphs(BATCH_FIXTURE, &server.url());
    let router = start_router(&file, "").await;
    let parcels = server.mock("GET", "/parcels")
        .with_body(r#"[{"code":"1","depot":{"region":"east"}},{"code":"1","depot":{"region":"west"}},{"code":"1","depot":{"region":"east"}}]"#)
        .expect(2)
        .create_async().await;
    let tracking = server.mock("POST", "/tracking")
        .match_body(mockito::Matcher::Json(json!({"keys":[{"code":"1","depot":{"region":"east"}},{"code":"1","depot":{"region":"west"}}]})))
        .with_body(r#"[{"code":"1","depot":{"region":"west"},"location":"truck"},{"code":"1","depot":{"region":"east"},"location":"warehouse"}]"#)
        .create_async().await;
    let body = router
        .send_graphql_request(
            "{ a: parcels { first: location } b: parcels { second: location } }",
            None,
            None,
        )
        .await
        .json_body()
        .await;
    assert_eq!(
        body,
        sonic_rs::json!({"data":{
            "a":[{"first":"warehouse"},{"first":"truck"},{"first":"warehouse"}],
            "b":[{"second":"warehouse"},{"second":"truck"},{"second":"warehouse"}]
        }})
    );
    parcels.assert_async().await;
    tracking.assert_async().await;
}

#[ntex::test]
async fn connectors_batch_reports_one_error_for_http_failure() {
    assert_connector_batch_failure(500, "{}", "CONNECTOR_FETCH").await;
}

#[ntex::test]
async fn connectors_batch_reports_one_error_for_non_array_mapping() {
    assert_connector_batch_failure(
        200,
        r#"{"code":"1","depot":{"region":"east"},"location":"truck"}"#,
        "CONNECTOR_RESPONSE_INVALID",
    )
    .await;
}

async fn assert_connector_batch_failure(status: usize, upstream_body: &str, code: &str) {
    let mut server = mockito::Server::new_async().await;
    let file = supergraph_temp_file_with_subgraphs(BATCH_FIXTURE, &server.url());
    let router = start_router(&file, "").await;
    let parcels = server
        .mock("GET", "/parcels")
        .with_body(
            r#"[{"code":"1","depot":{"region":"east"}},{"code":"2","depot":{"region":"west"}}]"#,
        )
        .create_async()
        .await;
    let tracking = server
        .mock("POST", "/tracking")
        .with_status(status)
        .with_body(upstream_body)
        .create_async()
        .await;
    let body = router
        .send_graphql_request("{ parcels { location } }", None, None)
        .await
        .json_body()
        .await;
    let body: Value = serde_json::from_str(&body.to_string()).unwrap();
    assert_eq!(
        body["data"],
        json!({"parcels":[{"location":null},{"location":null}]})
    );
    let errors = body["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{body}");
    assert!(errors[0].get("path").is_none(), "{body}");
    assert_eq!(errors[0]["extensions"]["code"], code);
    assert_eq!(errors[0]["extensions"]["affectedPath"], "parcels.@");
    parcels.assert_async().await;
    tracking.assert_async().await;
}

#[ntex::test]
async fn connectors_resolve_v04_abstract_entities_through_batch_fetch_aliases() {
    const FIXTURE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../bin/router/src/query_planner/tests/fixtures/connectors/nodes/supergraph.graphql"
    );
    let mut server = mockito::Server::new_async().await;
    let url = server.url();
    let router = fixture(
        FIXTURE,
        &[
            ("https://nodes.example.com", &url),
            ("http://reading.example.com", &url),
        ],
        "",
    )
    .await;
    let reading = server.mock("POST", "/")
        .with_header("content-type", "application/json")
        .with_body(r#"{"data":{"recent":[{"__typename":"Book","id":"book"}],"screenings":[{"__typename":"Film","id":"film"},{"__typename":"Film","id":"missing"}]}}"#)
        .create_async().await;
    let book = server
        .mock("GET", "/book")
        .with_body(r#"{"id":"book","kind":"book","title":"Atlas"}"#)
        .create_async()
        .await;
    let film = server
        .mock("GET", "/film")
        .with_body(r#"{"id":"film","kind":"film","director":"River"}"#)
        .create_async()
        .await;
    let missing = server
        .mock("GET", "/missing")
        .with_status(404)
        .with_body("{}")
        .create_async()
        .await;
    let body = router.send_graphql_request("{ recent { kind: __typename headline: title } screenings { kind: __typename filmmaker: director } }", None, None).await.json_body().await;
    let body: Value = serde_json::from_str(&body.to_string()).unwrap();
    assert_eq!(
        body["data"],
        json!({"recent":[{"kind":"Book","headline":"Atlas"}],"screenings":[{"kind":"Film","filmmaker":"River"},{"kind":"Film","filmmaker":null}]}),
        "{body}"
    );
    assert_eq!(body["errors"].as_array().unwrap().len(), 1);
    assert_eq!(body["errors"][0]["path"], json!(["screenings", 1]));
    assert_eq!(
        body["errors"][0]["extensions"]["connector"]["coordinate"],
        "nodes:Query.node[0]"
    );
    for mock in [reading, book, film, missing] {
        mock.assert_async().await;
    }
}

#[ntex::test]
async fn connectors_resolve_interface_objects_without_losing_concrete_types() {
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
    let catalog = server.mock("POST", "/graphql")
        .with_header("content-type", "application/json")
        .with_body(r#"{"data":{"shelf":[{"__typename":"Map","id":"map","scale":1000},{"__typename":"Journal","id":"journal","issue":23}]}}"#)
        .create_async().await;
    let map = server
        .mock("GET", "/circulation/map")
        .with_body(r#"{"id":"map","available":true}"#)
        .create_async()
        .await;
    let journal = server
        .mock("GET", "/circulation/journal")
        .with_body(r#"{"id":"journal","available":false}"#)
        .create_async()
        .await;
    let sample = server
        .mock("GET", "/circulation/sample")
        .with_body(r#"{"id":"sample","available":true}"#)
        .create_async()
        .await;
    let body = router.send_graphql_request("{ shelf { __typename available: inStock ... on Map { scale } ... on Journal { issue } } publicationSample { id inStock } }", None, None).await.json_body().await;
    assert_eq!(
        body,
        sonic_rs::json!({"data":{"shelf":[{"__typename":"Map","available":true,"scale":1000},{"__typename":"Journal","available":false,"issue":23}],"publicationSample":{"id":"sample","inStock":true}}})
    );
    for mock in [catalog, map, journal, sample] {
        mock.assert_async().await;
    }
}

#[ntex::test]
async fn connectors_defer_entity_hops_on_the_same_root_list() {
    let mut server = mockito::Server::new_async().await;
    let router = fixture(
        CATALOG_FIXTURE,
        &[("https://catalog.example.com", &server.url())],
        "defer:\n  enabled: true\n",
    )
    .await;
    let plants = server
        .mock("GET", "/store/plants?region=eu&order=name&limit=10")
        .with_body(r#"{"items":[{"sku":"rose","label":"Rose"}]}"#)
        .create_async()
        .await;
    let visits = server
        .mock("GET", "/store/plants/rose/observations?region=eu")
        .with_body(r#"[{"id":"one"},{"id":"two"}]"#)
        .create_async()
        .await;
    let detail = server
        .mock("GET", "/store/observations?region=eu&id=one&id=two")
        .with_body(r#"[{"id":"two","reference":"ref-two","notes":"second"},{"id":"one","reference":"ref-one","notes":"first"}]"#)
        .create_async()
        .await;
    let deferred = crate::defer::send_deferred(
        &router,
        r#"{ plants { name ... @defer(label: "visits") { observations { key: reference notes } } } }"#,
        None,
    )
    .await;
    assert_eq!(
        deferred.parts[0]["data"],
        json!({"plants":[{"name":"Rose"}]})
    );
    assert_eq!(
        deferred.parts[0]["pending"][0]["path"],
        json!(["plants", 0])
    );
    assert_eq!(deferred.parts[0]["pending"][0]["label"], "visits");
    assert_eq!(deferred.parts.last().unwrap()["hasNext"], false);
    assert_eq!(
        deferred.merged,
        json!({"data":{"plants":[{"name":"Rose","observations":[{"key":"ref-one","notes":"first"},{"key":"ref-two","notes":"second"}]}]}})
    );
    for mock in [plants, visits, detail] {
        mock.assert_async().await;
    }
}

#[ntex::test]
async fn connectors_supergraph_loads_with_none_routing_urls() {
    let path = CATALOG_FIXTURE;
    let router = TestRouter::builder()
        .inline_config(format!("supergraph:\n  source: file\n  path: {path}\n"))
        .build()
        .start()
        .await;

    let response = router
        .send_graphql_request("{ __typename }", None, None)
        .await;
    assert!(response.status().is_success());
    assert_eq!(
        response.json_body().await,
        sonic_rs::json!({"data": {"__typename": "Query"}})
    );
}

#[ntex::test]
async fn connectors_never_send_graphql_to_the_routing_url() {
    let mut server = mockito::Server::new_async().await;
    let subgraphs = TestSubgraphs::builder().build().start().await;
    let router = runtime(&server.url(), &format!(
        "override_subgraph_urls:\n  subgraphs:\n    warehouse_Query_stock_0:\n      url: \"{}/connector\"\n",
        subgraphs.url()
    )).await;
    let root = server
        .mock(
            "GET",
            "/v1/catalog/stock/default/default?scope=base&scope=source&scope=connector",
        )
        .with_body(r#"[{"id":"3","title":"Iris"}]"#)
        .create_async()
        .await;
    let quantity = server
        .mock(
            "GET",
            "/v1/catalog/stock/3/quantity?scope=base&scope=source&unit=pieces&title=Iris",
        )
        .with_body("12")
        .create_async()
        .await;
    let unavailable = server
        .mock(
            "GET",
            "/v1/catalog/stock/3/quantity?scope=base&scope=source&unit=box&title=Iris",
        )
        .with_status(503)
        .with_body(r#"{"detail":"Boxes unavailable"}"#)
        .create_async()
        .await;
    let response = router
        .send_graphql_request(
            r#"{ items: stock { id quantity boxes: quantity(unit: "box") } }"#,
            None,
            None,
        )
        .await;
    assert!(response.status().is_success());
    let body: Value = serde_json::from_str(&response.json_body().await.to_string()).unwrap();
    assert_eq!(
        body["data"],
        json!({"items":[{"id":"3","quantity":12,"boxes":null}]}),
        "{body}"
    );
    assert_eq!(body["errors"].as_array().unwrap().len(), 1);
    assert_eq!(body["errors"][0]["path"], json!(["items", 0, "boxes"]));
    assert_eq!(body["errors"][0]["message"], "Boxes unavailable");
    root.assert_async().await;
    quantity.assert_async().await;
    unavailable.assert_async().await;
    assert!(subgraphs
        .get_requests_log("connector")
        .unwrap_or_default()
        .is_empty());
}

#[ntex::test]
async fn connectors_mutations_execute_in_document_order() {
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };

    let mut server = mockito::Server::new_async().await;
    let router = runtime(
        &server.url(),
        "traffic_shaping:\n  all:\n    request_timeout: 500ms\n",
    )
    .await;
    let order = Arc::new(Mutex::new(Vec::new()));
    for (path, content_type, body, id, delay) in [
        ("update", "application/json", r#"{"id":"one"}"#, "one", 350),
        ("update", "application/json", r#"{"id":"two"}"#, "two", 250),
        (
            "submit",
            "application/x-www-form-urlencoded",
            "id=three+%26",
            "three",
            0,
        ),
    ] {
        let order = order.clone();
        server
            .mock(
                "POST",
                format!("/v1/catalog/{path}?scope=base&scope=source").as_str(),
            )
            .match_header("content-type", content_type)
            .match_body(body)
            .with_chunked_body(move |writer| {
                std::thread::sleep(Duration::from_millis(delay));
                order.lock().unwrap().push(id);
                write!(writer, "\"{id}\"")
            })
            .create_async()
            .await;
    }
    let response = router
        .send_graphql_request(
            r#"mutation {
        a: update(id: "one") b: update(id: "two") c: submit(id: "three &")
    }"#,
            None,
            None,
        )
        .await
        .json_body()
        .await;
    assert_eq!(
        response,
        sonic_rs::json!({"data":{"a":"one","b":"two","c":"three"}})
    );
    assert_eq!(*order.lock().unwrap(), ["one", "two", "three"]);
}

#[ntex::test]
async fn connectors_read_large_bodies_without_a_default_cap() {
    let mut server = mockito::Server::new_async().await;
    let router = runtime(&server.url(), "").await;
    let mut large = br#""large""#.to_vec();
    large.resize(16 * 1024 * 1024 + 1, b' ');
    server
        .mock("GET", "/plain/huge")
        .with_body(large)
        .create_async()
        .await;
    server
        .mock("GET", "/plain/small")
        .with_body(r#""ok""#)
        .create_async()
        .await;
    let response = router
        .send_graphql_request(
            r#"{ big: plain(id: "huge") small: plain(id: "small") }"#,
            None,
            None,
        )
        .await
        .json_body()
        .await;
    assert_eq!(
        response,
        sonic_rs::json!({"data":{"big":"large","small":"ok"}})
    );
}

#[ntex::test]
async fn connectors_run_query_aliases_concurrently_over_http1() {
    use std::time::Duration;

    let mut server = mockito::Server::new_async().await;
    let router = runtime(
        &server.url(),
        "traffic_shaping:\n  all:\n    allow_only_http2: true\n",
    )
    .await;
    let host = server.host_with_port();
    for path in ["/plain/left", "/plain/right"] {
        server
            .mock("GET", path)
            .match_header("host", host.as_str())
            .with_chunked_body(|writer| {
                std::thread::sleep(Duration::from_millis(350));
                writer.write_all(br#""ok""#)
            })
            .create_async()
            .await;
    }
    let response = tokio::time::timeout(Duration::from_millis(600), async {
        router
            .send_graphql_request(
                r#"{ a: plain(id: "left") b: plain(id: "right") }"#,
                None,
                None,
            )
            .await
            .json_body()
            .await
    })
    .await
    .expect("query aliases did not finish concurrently");
    assert_eq!(response, sonic_rs::json!({"data":{"a":"ok","b":"ok"}}));
}

#[ntex::test]
async fn connectors_do_not_inherit_insecure_subgraph_tls() {
    let (upstream, _) = crate::testkit::generate_tls_subgraph().await;
    let router = runtime(
        &upstream.url(),
        "traffic_shaping:\n  all:\n    tls:\n      insecure_skip_ca_verification: true\n",
    )
    .await;
    let response = router
        .send_graphql_request(r#"{ plain(id: "tls") }"#, None, None)
        .await
        .json_body()
        .await;
    let response: Value = serde_json::from_str(&response.to_string()).unwrap();
    assert_eq!(
        response["errors"][0]["extensions"]["code"], "HTTP_CLIENT_ERROR",
        "{response}"
    );
}

#[ntex::test]
async fn connectors_map_an_open_circuit_breaker_to_the_root_alias() {
    let mut server = mockito::Server::new_async().await;
    let router = runtime(&server.url(), "log:\n  format: json\ntraffic_shaping:\n  all:\n    circuit_breaker:\n      enabled: true\n      volume_threshold: 3\n      error_threshold: 50%\n      reset_timeout: 30s\n").await;
    let unavailable = server
        .mock("GET", "/plain/unavailable")
        .with_status(503)
        .with_body("null")
        .expect(4)
        .create_async()
        .await;
    let query = r#"{ lookup: plain(id: "unavailable") local(value: "ok") }"#;
    for expected in [
        "CONNECTOR_FETCH",
        "CONNECTOR_FETCH",
        "CONNECTOR_FETCH",
        "CONNECTOR_FETCH",
        "REQUEST_CIRCUIT_BREAKER_OPEN",
    ] {
        let (logs, response) = async {
            router
                .send_graphql_request(query, None, None)
                .await
                .json_body()
                .await
        }
        .capture_stdout_json_and_result()
        .await;
        let failure = logs.by_message("connector request failed");
        if expected == "REQUEST_CIRCUIT_BREAKER_OPEN" {
            let failure = failure.expect("open connector circuit should log at the default level");
            assert_eq!(failure["subgraph"], "warehouse");
            assert_eq!(failure["coordinate"], "warehouse:Query.plain[0]");
            assert_eq!(failure["failure"], "CircuitOpen");
        } else {
            assert!(
                failure.is_none(),
                "mapped status errors should not be logged"
            );
        }
        let response: Value = serde_json::from_str(&response.to_string()).unwrap();
        assert_eq!(response["data"], json!({"lookup":null,"local":"ok"}));
        assert_eq!(response["errors"][0]["path"], json!(["lookup"]));
        assert_eq!(
            response["errors"][0]["extensions"]["code"], expected,
            "{response}"
        );
    }
    unavailable.assert_async().await;
}

#[ntex::test]
async fn connectors_map_timeouts_to_the_root_alias() {
    let mut server = mockito::Server::new_async().await;
    let router = runtime(
        &server.url(),
        "traffic_shaping:\n  all:\n    request_timeout: 100ms\n",
    )
    .await;
    let url = server.url();
    let slow = server
        .mock("GET", "/plain/secret")
        .with_body_from_request(|_| {
            std::thread::sleep(std::time::Duration::from_millis(300));
            b"null".to_vec()
        })
        .create_async()
        .await;
    let query = r#"{ value: plain(id: "secret") local(value: "ok") }"#;
    let response = router
        .send_graphql_request(query, None, None)
        .await
        .json_body()
        .await;
    let value: Value = serde_json::from_str(&response.to_string()).unwrap();
    assert_eq!(value["data"], json!({"value":null,"local":"ok"}));
    assert_eq!(value["errors"][0]["path"], json!(["value"]));
    assert_eq!(value["errors"][0]["extensions"]["code"], "GATEWAY_TIMEOUT");
    assert!(!response.to_string().contains(&url));
    slow.assert_async().await;
}

#[ntex::test]
async fn connectors_redact_transport_failures() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let router = runtime(&url, "").await;
    drop(listener);
    let response = router
        .send_graphql_request(r#"{ lookup: plain(id: "private-value") }"#, None, None)
        .await
        .json_body()
        .await;
    let value: Value = serde_json::from_str(&response.to_string()).unwrap();
    assert_eq!(value["data"], json!({"lookup":null}));
    assert_eq!(value["errors"][0]["path"], json!(["lookup"]));
    assert_eq!(
        value["errors"][0]["extensions"]["code"],
        "HTTP_CLIENT_ERROR"
    );
    assert!(!response.to_string().contains(&url));
    assert!(!response.to_string().contains("private-value"));
}
