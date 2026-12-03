use super::*;

#[ntex::test]
async fn connectors_budget_admits_only_two_parallel_query_aliases() {
    let mut upstream = mockito::Server::new_async().await;
    let router = runtime(
        &upstream.url(),
        "connectors:\n  max_requests_per_operation_per_source: 2\n",
    )
    .await;
    let request = upstream
        .mock("GET", "/plain/same")
        .with_body(r#""ok""#)
        .expect(2)
        .create_async()
        .await;
    let response = router
        .send_graphql_request(
            r#"{ a: plain(id:"same") b: plain(id:"same") c: plain(id:"same") }"#,
            None,
            None,
        )
        .await
        .json_body()
        .await;
    let response: Value = serde_json::from_str(&response.to_string()).unwrap();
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
    request.assert_async().await;
}

#[ntex::test]
async fn connectors_deferred_batch_chunks_share_the_primary_source_budget() {
    let mut upstream = mockito::Server::new_async().await;
    let endpoint = upstream.url();
    let router = fixture(
        CATALOG_FIXTURE,
        &[],
        &format!(
            r#"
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
"#
        ),
    )
    .await;
    let plants = upstream
        .mock("GET", "/primary/plants?locale=eu&order=name&limit=10")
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
        .mock(
            "GET",
            mockito::Matcher::Regex("^/primary/observations\\?locale=eu&id=".into()),
        )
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
    let result = crate::defer::send_deferred(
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
