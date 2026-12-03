use super::*;
use crate::testkit::{
    otel::{spans_by_hive_kind as by_kind, OtlpCollector},
    stdout::StdoutLogCapture,
};

#[ntex::test]
async fn connectors_emit_redacted_http_spans_and_metrics() {
    let collector = OtlpCollector::start().await.unwrap();
    let mut upstream = mockito::Server::new_async().await;
    let endpoint = collector.http_traces_endpoint();
    let authority = upstream.host_with_port();
    let (host, port) = authority.rsplit_once(':').unwrap();
    let base = format!("http://{{$config.host}}:{port}/v1?scope=base");
    let config = format!(
        r#"
log: {{ format: json, filter: 'info,router::graphql_execution=debug' }}
connectors:
  sources:
    warehouse.warehouse:
      "$config": {{ host: '{host}', version: known-path-secret, token: known-token-secret }}
telemetry:
  tracing:
    exporters:
      - kind: otlp
        endpoint: {endpoint}
        protocol: http
        batch_processor: {{ scheduled_delay: 50ms, max_export_timeout: 2s }}
  metrics:
    exporters: [{{ kind: prometheus, path: /metrics }}]
    instrumentation:
      instruments:
        http.client.request.duration:
          attributes: {{ connector.source.name: true }}
"#
    );
    let request = upstream
        .mock(
            "GET",
            "/v1/catalog/inputs/known-path-secret?scope=base&scope=source",
        )
        .match_header("x-token", "known-token-secret")
        .match_header("traceparent", mockito::Matcher::Regex(".+".into()))
        .with_body("{}")
        .create_async()
        .await;
    let router = fixture(
        RUNTIME_FIXTURE,
        &[("http://0.0.0.0:4200/v1?scope=base", &base)],
        &config,
    )
    .await;
    let capture = StdoutLogCapture::new();
    let response = router
        .send_graphql_request("{ sourceInputs unsetVariables }", None, None)
        .await
        .json_body()
        .await;
    let logs: Vec<Value> = capture
        .lines()
        .iter()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let response: Value = serde_json::from_str(&response.to_string()).unwrap();
    assert!(response["errors"].is_null(), "{response}");
    request.assert_async().await;
    let diagnostic = logs
        .iter()
        .filter(|log| {
            log.get("message")
                .is_some_and(|message| message == "connector mapping reported problems")
        })
        .collect::<Vec<_>>();
    assert_eq!(diagnostic.len(), 1, "{diagnostic:?}");
    assert_eq!(diagnostic[0]["phase"], "response");
    assert!(diagnostic[0]["count"].as_u64().unwrap() > 0);
    assert!(logs
        .iter()
        .map(Value::to_string)
        .all(|line| !line.contains("known-path-secret") && !line.contains("known-token-secret")));
    let spans = collector
        .wait_for_spans(|spans| {
            !by_kind(spans, "http.client").is_empty()
                && !by_kind(spans, "graphql.connector.operation").is_empty()
        })
        .await;
    let http = by_kind(&spans, "http.client")[0];
    let connector = by_kind(&spans, "graphql.connector.operation")
        .into_iter()
        .find(|span| span.id == http.parent_span_id)
        .expect("connector operation span");
    assert_eq!(
        connector.attributes["hive.graphql.subgraph.name"],
        "warehouse"
    );
    assert_eq!(connector.attributes["connector.source.name"], "warehouse");
    assert_eq!(http.attributes["connector.url.template"], "/inputs/{}");
    for key in ["url.full", "url.path", "server.address", "server.port"] {
        assert!(
            !http.attributes.contains_key(key),
            "unexpected span attribute: {key}"
        );
    }
    for span in [connector, http] {
        assert!(span
            .attributes
            .values()
            .all(|value| !value.contains("known-path-secret")
                && !value.contains("known-token-secret")));
    }

    let scrape = router
        .serv()
        .get("/metrics")
        .send()
        .await
        .unwrap()
        .string_body()
        .await;
    let duration = scrape
        .lines()
        .find(|line| {
            line.starts_with("http_client_request_duration_seconds_count{")
                && line.contains("subgraph_name=\"warehouse\"")
        })
        .expect("connector request duration");
    assert!(
        duration.contains("connector_source_name=\"warehouse\""),
        "{duration}"
    );
    assert!(duration.ends_with(" 1"), "{duration}");
    assert!(!duration.contains("server_address"), "{duration}");
    assert!(!duration.contains("server_port"), "{duration}");
    let active = scrape
        .lines()
        .find(|line| {
            line.starts_with("http_client_active_requests{")
                && line.contains("subgraph_name=\"warehouse\"")
        })
        .expect("connector active requests");
    assert!(!active.contains("connector_source_name"), "{active}");
    assert!(active.ends_with(" 0"), "{active}");
}
