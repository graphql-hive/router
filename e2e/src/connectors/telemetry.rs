use crate::testkit::{
    otel::{spans_by_hive_kind, OtlpCollector},
    stdout::CaptureStdoutExt,
    ClientResponseExt, TestRouter,
};

#[ntex::test]
async fn should_emit_redacted_http_spans_and_metrics() {
    let collector = OtlpCollector::start().await.unwrap();
    let mut upstream = mockito::Server::new_async().await;
    let endpoint = collector.http_traces_endpoint();
    let authority = upstream.host_with_port();
    let (host, port) = authority.rsplit_once(':').unwrap();
    let base = format!("http://{{$config.host}}:{port}/v1?scope=base");
    let supergraph = tempfile::NamedTempFile::with_suffix(".graphql").unwrap();
    std::fs::write(
        supergraph.path(),
        include_str!("runtime.graphql").replace("http://0.0.0.0:4200/v1?scope=base", &base),
    )
    .unwrap();
    let supergraph_path = supergraph.path().display();
    let router = TestRouter::builder()
        .inline_config(format!(
        r#"
            supergraph:
              source: file
              path: {supergraph_path}
            error_masking:
              all:
                enabled: false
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
            "#,
        ))
        .build()
        .start()
        .await;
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
    let logs = async {
        let response = router
            .send_graphql_request("{ sourceInputs unsetVariables }", None, None)
            .await
            .json_body()
            .await;
        assert_eq!(response["errors"], sonic_rs::json!(null), "{response}");
    }
    .capture_stdout_lines()
    .await;
    request.assert_async().await;
    let diagnostic = logs
        .iter()
        // the otlp collector also prints plain text to stdout while exports arrive
        .filter(|line| line.starts_with('{'))
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("router JSON log"))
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
        .all(|line| !line.contains("known-path-secret") && !line.contains("known-token-secret")));
    let spans = collector
        .wait_for_spans(|spans| {
            !spans_by_hive_kind(spans, "http.client").is_empty()
                && !spans_by_hive_kind(spans, "graphql.connector.operation").is_empty()
        })
        .await;
    let http = spans_by_hive_kind(&spans, "http.client")[0];
    let connector = spans_by_hive_kind(&spans, "graphql.connector.operation")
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
