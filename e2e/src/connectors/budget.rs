use serde_json::{json, Value};

use crate::{
    defer::send_deferred,
    testkit::{ClientResponseExt, TestRouter},
};

#[ntex::test]
async fn should_fail_the_field_when_a_mapping_exceeds_its_budget() {
    let mut server = mockito::Server::new_async().await;
    let supergraph = tempfile::NamedTempFile::with_suffix(".graphql").unwrap();
    std::fs::write(
        supergraph.path(),
        include_str!("../../../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql")
            .replace(r#"body: "id: $args.id""#, r#"body: "id: $args.id->split('')->joinNotNull($args.id)""#)
            .replace(r#"selection: "$.answer""#, r#"selection: "$.answer->split('')->joinNotNull($.answer)""#)
            .replace(r#"isSuccess: "$.accepted""#, r#"isSuccess: "$.accepted->split('')->joinNotNull($.accepted)->eq('y')""#),
    )
    .unwrap();
    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: {}
            error_masking:
              all:
                enabled: false
            "#,
            supergraph.path().display()
        ))
        .with_subgraphs_url(server.url())
        .build()
        .start()
        .await;
    let denied = server
        .mock("POST", mockito::Matcher::Any)
        .expect(0)
        .create_async()
        .await;
    let value = "x".repeat(8193);
    let accepted = server
        .mock("GET", "/inspection/test")
        .with_body(json!({"accepted": "y", "answer": value}).to_string())
        .create_async()
        .await;
    let undecided = server
        .mock("GET", "/inspection/undecided")
        .with_body(json!({"accepted": value, "answer": "ok"}).to_string())
        .create_async()
        .await;
    for (query, code) in [
        (
            format!(r#"mutation {{ result: update(id: "{value}") }}"#),
            "CONNECTOR_FETCH",
        ),
        (
            r#"{ result: inspection(id: "test") }"#.into(),
            "CONNECTOR_RESPONSE_INVALID",
        ),
        (
            r#"{ result: inspection(id: "undecided") }"#.into(),
            "CONNECTOR_RESPONSE_INVALID",
        ),
    ] {
        let response = router
            .send_graphql_request(&query, None, None)
            .await
            .string_body()
            .await;
        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["data"], json!({"result": null}), "{response}");
        assert_eq!(response["errors"][0]["path"], json!(["result"]));
        assert_eq!(
            response["errors"][0]["extensions"]["code"], code,
            "{response}"
        );
    }
    denied.assert_async().await;
    accepted.assert_async().await;
    undecided.assert_async().await;
}

#[ntex::test]
async fn should_share_source_budget_across_fetches_but_not_operations() {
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
        .with_subgraphs_url(server.url())
        .build()
        .start()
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
        ).await.string_body().await;
        let response: Value = serde_json::from_str(&response).unwrap();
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
        .string_body()
        .await;
    let response: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(response["data"], json!({"plain": null, "local": "virtual"}));
    assert_eq!(
        response["errors"][0]["extensions"]["code"],
        "REQUEST_LIMIT_EXCEEDED"
    );
    admitted.assert_async().await;
    denied.assert_async().await;
}

#[ntex::test]
async fn should_admit_only_two_parallel_query_aliases_with_a_source_budget() {
    let mut upstream = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .capture_logs()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false
            connectors:
              max_requests_per_operation_per_source: 2
            log: { format: json }
            "#,
        )
        .with_subgraphs_url(upstream.url())
        .build()
        .start()
        .await;
    let request = upstream
        .mock("GET", "/plain/same")
        .with_body(r#""ok""#)
        .expect(1)
        .create_async()
        .await;
    let response = router
        .send_graphql_request(
            r#"{ a: plain(id:"same") b: plain(id:"same") c: plain(id:"same") }"#,
            None,
            None,
        )
        .await
        .string_body()
        .await;
    let response: Value = serde_json::from_str(&response).unwrap();
    let errors = response["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{response}");
    assert_eq!(errors[0]["extensions"]["code"], "REQUEST_LIMIT_EXCEEDED");
    let rejected = errors[0]["path"][0].as_str().unwrap();
    assert!(["a", "b", "c"].contains(&rejected));
    for alias in ["a", "b", "c"] {
        assert_eq!(
            response["data"][alias],
            if alias == rejected {
                Value::Null
            } else {
                json!("ok")
            }
        );
    }
    let logs = router.logs();
    let exhausted = logs
        .lines_json
        .iter()
        .filter(|log| {
            log.get("message")
                .is_some_and(|message| message == "connector request budget exhausted")
        })
        .collect::<Vec<_>>();
    assert_eq!(exhausted.len(), 1, "{exhausted:?}");
    assert_eq!(exhausted[0]["level"], "WARN");
    assert_eq!(exhausted[0]["target"], "router::executor");
    assert_eq!(exhausted[0]["subgraph"], "warehouse");
    assert_eq!(exhausted[0]["coordinate"], "warehouse:Query.plain[0]");
    assert_eq!(exhausted[0]["limit"], 2);
    // a rejected budget is not an upstream failure
    assert!(logs.by_message("connector fetch failed").is_none());
    request.assert_async().await;
}

#[ntex::test]
async fn should_share_the_primary_source_budget_with_deferred_batch_chunks() {
    let mut upstream = mockito::Server::new_async().await;
    let endpoint = upstream.url();
    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/catalog/supergraph.graphql
            error_masking:
              all:
                enabled: false
            defer: {{ enabled: true }}
            connectors:
              max_requests_per_operation_per_source: 1
              sources:
                catalog.catalog:
                  override_url: {endpoint}/primary
                  "$config": {{ locale: eu }}
                  max_requests_per_operation: 3
                status.catalog:
                  override_url: {endpoint}/secondary
            "#,
        ))
        .build()
        .start()
        .await;
    let plants = upstream
        .mock("GET", "/primary/plants")
        .match_query(mockito::Matcher::UrlEncoded("locale".into(), "eu".into()))
        .with_body(r#"{"items":[{"sku":"rose","label":"Rose"}]}"#)
        .create_async()
        .await;
    let visits = upstream
        .mock("GET", "/primary/plants/rose/observations?locale=eu")
        .with_body(
            json!((1..=26)
                .map(|id| json!({"id": id.to_string()}))
                .collect::<Vec<_>>())
            .to_string(),
        )
        .create_async()
        .await;
    let details = upstream
        .mock("GET", "/primary/observations")
        .match_query(mockito::Matcher::UrlEncoded("locale".into(), "eu".into()))
        .with_body(
            json!((1..=26)
                .map(|id| json!({"id": id.to_string(), "notes": "present"}))
                .collect::<Vec<_>>())
            .to_string(),
        )
        .create_async()
        .await;
    let health = upstream
        .mock("GET", "/secondary/health")
        .with_header("content-type", "text/plain")
        .with_body("ready")
        .create_async()
        .await;
    let result = send_deferred(
        &router,
        "{ health plants { name ... @defer { observations { notes } } } }",
        None,
    )
    .await;
    assert_eq!(
        result.parts[0]["data"],
        json!({"health": "ready", "plants": [{"name": "Rose"}]})
    );
    let encoded = result
        .parts
        .iter()
        .skip(1)
        .map(Value::to_string)
        .collect::<String>();
    assert_eq!(
        encoded.matches("REQUEST_LIMIT_EXCEEDED").count(),
        1,
        "{encoded}"
    );
    for mock in [plants, visits, details, health] {
        mock.assert_async().await;
    }
}
