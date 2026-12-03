use super::*;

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
