use std::time::Duration;

use serde_json::{json, Value};

use crate::testkit::{some_header_map, ClientResponseExt, Gate, TestRouter, TestSubgraphs};

#[ntex::test]
async fn should_project_root_aliases_and_isolate_headers() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false
            headers:
              all:
                request:
                  - propagate:
                      named: x-confidential
            "#,
        )
        .with_subgraphs_url(server.url())
        .build()
        .start()
        .await;
    let first = server.mock("GET", "/v1/catalog/stock/a%2Fb%3F%23%252F%C3%A9/a%2Fb%3F%23%252F%C3%A9?scope=base&scope=source&scope=connector&label=a%26b%3Dc&label=")
        .match_header("x-confidential", mockito::Matcher::Missing)
        .match_header("x-track", "trace")
        .match_header("x-shared", "warehouse")
        .match_header("content-type", mockito::Matcher::Missing)
        .with_header("x-origin", "bin-1")
        .with_body(r#"[{"id":"1","title":"Rose"},{"id":"2","title":{"name":"Tulip"}}]"#)
        .create_async().await;
    let default_arg = server
        .mock(
            "GET",
            "/v1/catalog/stock/default/default?scope=base&scope=source&scope=connector",
        )
        .with_body(r#"[{"id":3,"title":"Iris"},{"id":true,"title":"Poppy"}]"#)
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
                "x-client-track" => "trace",
                "x-confidential" => "private"
            },
        )
        .await;
    insta::assert_snapshot!(response.json_body_string_pretty().await, @r#"
    {
      "data": {
        "one": [
          {
            "name": "Rose",
            "origin": "bin-1",
            "track": "trace",
            "kind": "Stock"
          },
          {
            "name": null,
            "origin": "bin-1",
            "track": "trace",
            "kind": "Stock"
          }
        ],
        "two": [
          {
            "id": "3"
          },
          null
        ],
        "local": "done"
      }
    }
    "#);
    first.assert_async().await;
    default_arg.assert_async().await;
}

#[ntex::test]
async fn should_project_aliased_typenames_on_abstract_results() {
    let mut server = mockito::Server::new_async().await;
    let supergraph = tempfile::NamedTempFile::with_suffix(".graphql").unwrap();
    std::fs::write(
        supergraph.path(),
        include_str!("../../../bin/router/src/query_planner/tests/fixtures/connectors/nodes/supergraph.graphql")
            .replace("  title: String", "  related: Node @join__field(graph: NODES)\n  title: String")
            .replace(r#"selection: "id""#, r#"selection: """
                ... kind->match(
                    ['book', {__typename: 'Book', title, related: {__typename: 'Film'}}],
                    ['film', {__typename: 'Film', director}]
                )
            """"#),
    )
    .unwrap();
    let router = TestRouter::builder()
        .inline_config(format!(
            "supergraph: {{ source: file, path: {} }}",
            supergraph.path().display()
        ))
        .with_subgraphs_url(server.url())
        .with_subgraph_origins(super::NODES_ORIGINS)
        .build()
        .start()
        .await;
    let nodes = server
        .mock("GET", "/")
        .with_body(r#"[{"kind":"book","title":"Dune"},{"kind":"film","director":"Villeneuve"}]"#)
        .create_async()
        .await;
    let response = router
        .send_graphql_request(
            "query($skip: Boolean!) { nodes {
                type: __typename
                ... on Book { title related { hidden: __typename @skip(if: $skip) kind: __typename } }
                ... on Film { __typename director }
            } }",
            Some(sonic_rs::json!({"skip": true})),
            None,
        )
        .await
        .string_body()
        .await;
    assert_eq!(
        serde_json::from_str::<Value>(&response).unwrap(),
        json!({"data":{"nodes":[
            {"type":"Book", "title":"Dune", "related":{"kind":"Film"}},
            {"type":"Film", "__typename":"Film", "director":"Villeneuve"}
        ]}})
    );
    nodes.assert_async().await;
}

#[ntex::test]
async fn should_prune_unrequested_fields_before_mapping_abstract_results() {
    let mut server = mockito::Server::new_async().await;
    let supergraph = tempfile::NamedTempFile::with_suffix(".graphql").unwrap();
    let mut fields = String::from("  id: ID!");
    let mut mapping =
        String::from("id: sku __typename: kind->match(['book', 'Book'], ['film', 'Film'])");
    for i in 0..48 {
        fields.push_str(&format!(" extra{i}: String"));
        mapping.push_str(&format!(" extra{i}: text->split('')->joinNotNull($.text)"));
    }
    std::fs::write(
        supergraph.path(),
        include_str!("../../../bin/router/src/query_planner/tests/fixtures/connectors/nodes/supergraph.graphql")
            .replace("  id: ID!", &fields)
            .replace(r#"selection: "id""#, &format!(r#"selection: "{mapping}""#)),
    )
    .unwrap();
    let router = TestRouter::builder()
        .inline_config(format!(
            "supergraph: {{ source: file, path: {} }}",
            supergraph.path().display()
        ))
        .with_subgraphs_url(server.url())
        .with_subgraph_origins(super::NODES_ORIGINS)
        .build()
        .start()
        .await;
    // evaluating even one extra field would exhaust the mapping budget
    let nodes = server
        .mock("GET", "/")
        .with_body(
            json!([
                {"sku": 1, "kind": "book", "text": "x".repeat(8193)},
                {"sku": 2, "kind": "film"}
            ])
            .to_string(),
        )
        .create_async()
        .await;
    let response = router
        .send_graphql_request("{ list: nodes { key: id type: __typename } }", None, None)
        .await
        .string_body()
        .await;
    assert_eq!(
        serde_json::from_str::<Value>(&response).unwrap(),
        json!({"data":{"list":[
            {"key":"1", "type":"Book"}, {"key":"2", "type":"Film"}
        ]}})
    );
    nodes.assert_async().await;
}

#[ntex::test]
async fn should_override_source_url_and_supply_mapping_inputs() {
    let mut server = mockito::Server::new_async().await;
    let upstream = server.url();
    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false
            connectors:
              sources:
                warehouse.warehouse:
                  override_url: {upstream}/override?scope=override
                  "$config":
                    version: v3
                    token: {{ from_env: HIVE_CONNECTOR_TEST_ABSENT, default: config-token }}
                    enabled: true
                    items: [1, null, {{flag: false}}]
            "#,
        ))
        .with_subgraphs_url("http://127.0.0.1:1".to_owned())
        .build()
        .start()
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
        .string_body()
        .await;
    let response: Value = serde_json::from_str(&response).unwrap();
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
async fn should_decode_response_formats_and_map_errors_to_aliases() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false
            "#,
        )
        .with_subgraphs_url(server.url())
        .build()
        .start()
        .await;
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
        .string_body()
        .await;
    let response: Value = serde_json::from_str(&response).unwrap();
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
async fn should_map_sourceless_errors_and_non_boolean_success() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false
            "#,
        )
        .with_subgraphs_url(server.url())
        .build()
        .start()
        .await;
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
    }"#,
            None,
            None,
        )
        .await
        .string_body()
        .await;
    let response: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(response["data"], json!({"denied":null,"ambiguous":null}));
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
async fn should_never_send_graphql_to_the_routing_url() {
    let mut server = mockito::Server::new_async().await;
    let subgraphs = TestSubgraphs::builder().build().start().await;
    let subgraphs_url = subgraphs.url();
    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false
            override_subgraph_urls:
              subgraphs:
                warehouse_Query_stock_0:
                  url: "{subgraphs_url}/connector"
            "#,
        ))
        .with_subgraphs_url(server.url())
        .build()
        .start()
        .await;
    let root = server
        .mock("GET", "/v1/catalog/stock/default/default")
        .match_query(mockito::Matcher::Any)
        .with_body(r#"[{"id":"3","title":"Iris"}]"#)
        .create_async()
        .await;
    let quantity_query = |unit: &str| {
        mockito::Matcher::AllOf(vec![
            mockito::Matcher::UrlEncoded("unit".into(), unit.into()),
            mockito::Matcher::UrlEncoded("title".into(), "Iris".into()),
        ])
    };
    let quantity = server
        .mock("GET", "/v1/catalog/stock/3/quantity")
        .match_query(quantity_query("pieces"))
        .with_body("12")
        .create_async()
        .await;
    let unavailable = server
        .mock("GET", "/v1/catalog/stock/3/quantity")
        .match_query(quantity_query("box"))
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
    let body: Value = serde_json::from_str(&response.string_body().await).unwrap();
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
async fn should_execute_mutations_in_document_order() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false
            "#,
        )
        .with_subgraphs_url(server.url())
        .build()
        .start()
        .await;
    let gate = Gate::default();
    for (path, content_type, body, id) in [
        ("update", "application/json", r#"{"id":"one"}"#, "one"),
        ("update", "application/json", r#"{"id":"two"}"#, "two"),
        (
            "submit",
            "application/x-www-form-urlencoded",
            "id=three+%26",
            "three",
        ),
    ] {
        let wait = gate.waiter();
        server
            .mock(
                "POST",
                format!("/v1/catalog/{path}?scope=base&scope=source").as_str(),
            )
            .match_header("content-type", content_type)
            .match_body(body)
            .with_chunked_body(move |writer| {
                wait(id);
                write!(writer, "\"{id}\"")
            })
            .create_async()
            .await;
    }
    // each mutation is held until the previous ones were released, so a concurrent
    // dispatch shows up as an extra arrival
    let (response, _) = tokio::time::timeout(
        Duration::from_secs(10),
        futures::future::join(
            async {
                router
                    .send_graphql_request(
                        r#"mutation {
        a: update(id: "one") b: update(id: "two") c: submit(id: "three &")
    }"#,
                        None,
                        None,
                    )
                    .await
                    .json_body_string_pretty()
                    .await
            },
            async {
                let expected = ["one", "two", "three"];
                for count in 1..=expected.len() {
                    assert_eq!(gate.arrivals(count).await, expected[..count]);
                    gate.release();
                }
            },
        ),
    )
    .await
    .expect("mutations did not finish");
    insta::assert_snapshot!(response, @r#"
    {
      "data": {
        "a": "one",
        "b": "two",
        "c": "three"
      }
    }
    "#);
}
