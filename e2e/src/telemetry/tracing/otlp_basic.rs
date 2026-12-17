use std::time::Duration;

use crate::testkit::{
    otel::{CollectedSpan, OtlpCollector},
    ClientResponseExt, ResponseLike, TestRouter, TestSubgraphs,
};

/// Verify OTLP exporter works with HTTP protocol
#[ntex::test]
async fn test_otlp_http_export_with_graphql_request() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let _insta_settings_guard = otlp_collector.insta_filter_settings().bind_to_scope();
    let otlp_endpoint = otlp_collector.http_traces_endpoint();

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {supergraph_path}

          telemetry:
            tracing:
              exporters:
                - kind: otlp
                  endpoint: {otlp_endpoint}
                  protocol: http
                  batch_processor:
                    scheduled_delay: 50ms
                    max_export_timeout: 2s
      "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    let res = router
        .send_graphql_request("{ users { id } }", None, None)
        .await;

    assert!(res.status().is_success());

    // Wait for exports to be sent
    let http_server_span = otlp_collector
        .wait_for_span_by_hive_kind_one("http.server")
        .await;
    let operation_span = otlp_collector
        .wait_for_span_by_hive_kind_one("graphql.operation")
        .await;
    let parse_span = otlp_collector
        .wait_for_span_by_hive_kind_one("graphql.parse")
        .await;
    let validate_span = otlp_collector
        .wait_for_span_by_hive_kind_one("graphql.validate")
        .await;
    let variable_coercion_span = otlp_collector
        .wait_for_span_by_hive_kind_one("graphql.variable_coercion")
        .await;
    let plan_span = otlp_collector
        .wait_for_span_by_hive_kind_one("graphql.plan")
        .await;
    let execution_span = otlp_collector
        .wait_for_span_by_hive_kind_one("graphql.execute")
        .await;
    let subgraph_operation_span = otlp_collector
        .wait_for_span_by_hive_kind_one("graphql.subgraph.operation")
        .await;
    let http_inflight_span = otlp_collector
        .wait_for_span_by_hive_kind_one("http.inflight")
        .await;
    let http_client_span = otlp_collector
        .wait_for_span_by_hive_kind_one("http.client")
        .await;

    insta::assert_snapshot!(
      http_server_span,
      @"
    Span: http.server
      Kind: Server
      Status: message='' code='0'
      Attributes:
        client.address: [address]
        client.port: [port]
        hive.kind: http.server
        http.request.body.size: 45
        http.request.method: POST
        http.response.body.size: 86
        http.response.status_code: 200
        http.route: /graphql
        network.peer.address: [address]
        network.peer.port: [port]
        network.protocol.version: 1.1
        router.request_id: [request_id]
        server.address: localhost
        server.port: [port]
        target: hive-router
        url.full: /graphql
        url.path: /graphql
        url.scheme: http
    "
    );

    insta::assert_snapshot!(
      operation_span,
      @r"
    Span: graphql.operation
      Kind: Server
      Status: message='' code='0'
      Attributes:
        graphql.document.hash: 6258881170828510919
        graphql.operation.type: query
        hive.graphql.operation.hash: e92177e49c0010d4e52929531ebe30c9
        hive.kind: graphql.operation
        hive.supergraph.name: default
        target: hive-router
    "
    );

    insta::assert_snapshot!(
      parse_span,
      @r"
    Span: graphql.parse
      Kind: Internal
      Status: message='' code='0'
      Attributes:
        cache.hit: false
        graphql.document.hash: 6258881170828510919
        graphql.operation.type: query
        hive.kind: graphql.parse
        target: hive-router
    "
    );

    insta::assert_snapshot!(
      validate_span,
      @r"
    Span: graphql.validate
      Kind: Internal
      Status: message='' code='0'
      Attributes:
        cache.hit: false
        hive.kind: graphql.validate
        target: hive-router
    "
    );

    insta::assert_snapshot!(
      variable_coercion_span,
      @r"
    Span: graphql.variable_coercion
      Kind: Internal
      Status: message='' code='0'
      Attributes:
        hive.kind: graphql.variable_coercion
        target: hive-router
    "
    );

    insta::assert_snapshot!(
      plan_span,
      @r"
    Span: graphql.plan
      Kind: Internal
      Status: message='' code='0'
      Attributes:
        cache.hit: false
        hive.kind: graphql.plan
        target: hive-router
    "
    );

    insta::assert_snapshot!(
      execution_span,
      @r"
    Span: graphql.execute
      Kind: Internal
      Status: message='' code='0'
      Attributes:
        hive.kind: graphql.execute
        target: hive-router
    "
    );

    insta::assert_snapshot!(
      subgraph_operation_span,
      @r"
    Span: graphql.subgraph.operation
      Kind: Client
      Status: message='' code='0'
      Attributes:
        graphql.document.hash: 7148583861642513753
        graphql.operation.type: query
        hive.graphql.subgraph.name: accounts
        hive.kind: graphql.subgraph.operation
        target: hive-router
    "
    );

    insta::assert_snapshot!(
      http_inflight_span,
      @r"
    Span: http.inflight
      Kind: Internal
      Status: message='' code='1'
      Attributes:
        hive.inflight.key: [random]
        hive.inflight.role: leader
        hive.kind: http.inflight
        http.request.body.size: 23
        http.request.method: POST
        http.response.body.size: 86
        http.response.status_code: 200
        network.protocol.version: 1.1
        server.address: [address]
        server.port: [port]
        target: hive-router
        url.full: http://[address]:[port]/accounts
        url.path: /accounts
        url.scheme: http
    "
    );

    insta::assert_snapshot!(
      http_client_span,
      @r"
    Span: http.client
      Kind: Client
      Status: message='' code='1'
      Attributes:
        hive.kind: http.client
        http.request.body.size: 23
        http.request.method: POST
        http.response.body.size: 86
        http.response.status_code: 200
        network.protocol.version: 1.1
        server.address: [address]
        server.port: [port]
        target: hive-router
        url.full: http://[address]:[port]/accounts
        url.path: /accounts
        url.scheme: http
    "
    );
}

#[ntex::test]
async fn test_otlp_marks_graphql_errors_as_errors_on_operation_and_root_spans() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_traces_endpoint();

    let subgraphs = TestSubgraphs::builder()
        .with_on_request(|request| {
            (request.path == "/accounts").then(|| {
                let mut headers = http::HeaderMap::new();
                headers.insert(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/json"),
                );
                ResponseLike::new(
                    axum::http::StatusCode::OK,
                    Some(
                        r#"{"data":{"users":null},"errors":[{"message":"users failed"}]}"#
                            .to_string(),
                    ),
                    Some(headers),
                )
            })
        })
        .build()
        .start()
        .await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {supergraph_path}

          telemetry:
            tracing:
              exporters:
                - kind: otlp
                  endpoint: {otlp_endpoint}
                  protocol: http
                  batch_processor:
                    scheduled_delay: 50ms
                    max_export_timeout: 2s
      "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::ACCEPT,
        http::HeaderValue::from_static("application/json"),
    );
    let response = router
        .send_graphql_request("{ users { id } }", None, Some(headers))
        .await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);

    let root = otlp_collector
        .wait_for_span_by_hive_kind_one("http.server")
        .await;
    let operation = otlp_collector
        .wait_for_span_by_hive_kind_one("graphql.operation")
        .await;

    assert_eq!(root.status.as_ref().map(|status| status.code), Some(2));
    assert_eq!(operation.status.as_ref().map(|status| status.code), Some(2));
}

/// The operation span's error codes cover every error in the response: the subgraph's and the
/// one writing the response finds (a null in a non-null field). They're recorded in two batches
#[ntex::test]
async fn test_otlp_operation_error_codes_cover_every_batch() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_traces_endpoint();

    let subgraphs = TestSubgraphs::builder()
        .with_on_request(|request| {
            // accounts sends a null id (the writer's error), products an error of its own
            let body = match request.path.as_str() {
                "/accounts" => r#"{"data":{"users":[{"id":null}]}}"#,
                "/products" => {
                    r#"{"data":{"topProducts":null},"errors":[{"message":"products failed","extensions":{"code":"FROM_SUBGRAPH"}}]}"#
                }
                _ => return None,
            };
            let mut headers = http::HeaderMap::new();
            headers.insert(
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static("application/json"),
            );
            Some(ResponseLike::new(
                axum::http::StatusCode::OK,
                Some(body.to_string()),
                Some(headers),
            ))
        })
        .build()
        .start()
        .await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {supergraph_path}

          telemetry:
            tracing:
              exporters:
                - kind: otlp
                  endpoint: {otlp_endpoint}
                  protocol: http
                  batch_processor:
                    scheduled_delay: 50ms
                    max_export_timeout: 2s
      "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    let response = router
        .send_graphql_request("{ users { id } topProducts { upc } }", None, None)
        .await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let body = response.string_body().await;
    assert!(body.contains("NON_NULL_VIOLATION"), "{body}");

    let operation = otlp_collector
        .wait_for_span_by_hive_kind_one("graphql.operation")
        .await;
    let codes = operation
        .attributes
        .get("hive.graphql.error.codes")
        .expect("error codes on the operation span");
    assert_eq!(codes, "FROM_SUBGRAPH,NON_NULL_VIOLATION");
}

#[ntex::test]
async fn test_otlp_grpc_export_with_graphql_request() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let _insta_settings_guard = otlp_collector.insta_filter_settings().bind_to_scope();
    let otlp_endpoint = otlp_collector.grpc_endpoint();

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {supergraph_path}

          telemetry:
            tracing:
              exporters:
                - kind: otlp
                  endpoint: {otlp_endpoint}
                  protocol: grpc
                  batch_processor:
                    scheduled_delay: 50ms
                    max_export_timeout: 2s
      "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    let res = router
        .send_graphql_request("{ users { id } }", None, None)
        .await;

    assert!(res.status().is_success());

    // Wait for exports to be sent
    let http_server_span = otlp_collector
        .wait_for_span_by_hive_kind_one("http.server")
        .await;
    let operation_span = otlp_collector
        .wait_for_span_by_hive_kind_one("graphql.operation")
        .await;
    let parse_span = otlp_collector
        .wait_for_span_by_hive_kind_one("graphql.parse")
        .await;
    let validate_span = otlp_collector
        .wait_for_span_by_hive_kind_one("graphql.validate")
        .await;
    let variable_coercion_span = otlp_collector
        .wait_for_span_by_hive_kind_one("graphql.variable_coercion")
        .await;
    let plan_span = otlp_collector
        .wait_for_span_by_hive_kind_one("graphql.plan")
        .await;
    let execution_span = otlp_collector
        .wait_for_span_by_hive_kind_one("graphql.execute")
        .await;
    let subgraph_operation_span = otlp_collector
        .wait_for_span_by_hive_kind_one("graphql.subgraph.operation")
        .await;
    let http_inflight_span = otlp_collector
        .wait_for_span_by_hive_kind_one("http.inflight")
        .await;
    let http_client_span = otlp_collector
        .wait_for_span_by_hive_kind_one("http.client")
        .await;

    insta::assert_snapshot!(
      http_server_span,
      @"
    Span: http.server
      Kind: Server
      Status: message='' code='0'
      Attributes:
        client.address: [address]
        client.port: [port]
        hive.kind: http.server
        http.request.body.size: 45
        http.request.method: POST
        http.response.body.size: 86
        http.response.status_code: 200
        http.route: /graphql
        network.peer.address: [address]
        network.peer.port: [port]
        network.protocol.version: 1.1
        router.request_id: [request_id]
        server.address: localhost
        server.port: [port]
        target: hive-router
        url.full: /graphql
        url.path: /graphql
        url.scheme: http
    "
    );

    insta::assert_snapshot!(
      operation_span,
      @r"
    Span: graphql.operation
      Kind: Server
      Status: message='' code='0'
      Attributes:
        graphql.document.hash: 6258881170828510919
        graphql.operation.type: query
        hive.graphql.operation.hash: e92177e49c0010d4e52929531ebe30c9
        hive.kind: graphql.operation
        hive.supergraph.name: default
        target: hive-router
    "
    );

    insta::assert_snapshot!(
      parse_span,
      @r"
    Span: graphql.parse
      Kind: Internal
      Status: message='' code='0'
      Attributes:
        cache.hit: false
        graphql.document.hash: 6258881170828510919
        graphql.operation.type: query
        hive.kind: graphql.parse
        target: hive-router
    "
    );

    insta::assert_snapshot!(
      validate_span,
      @r"
    Span: graphql.validate
      Kind: Internal
      Status: message='' code='0'
      Attributes:
        cache.hit: false
        hive.kind: graphql.validate
        target: hive-router
    "
    );

    insta::assert_snapshot!(
      variable_coercion_span,
      @r"
    Span: graphql.variable_coercion
      Kind: Internal
      Status: message='' code='0'
      Attributes:
        hive.kind: graphql.variable_coercion
        target: hive-router
    "
    );

    insta::assert_snapshot!(
      plan_span,
      @r"
    Span: graphql.plan
      Kind: Internal
      Status: message='' code='0'
      Attributes:
        cache.hit: false
        hive.kind: graphql.plan
        target: hive-router
    "
    );

    insta::assert_snapshot!(
      execution_span,
      @r"
    Span: graphql.execute
      Kind: Internal
      Status: message='' code='0'
      Attributes:
        hive.kind: graphql.execute
        target: hive-router
    "
    );

    insta::assert_snapshot!(
      subgraph_operation_span,
      @r"
    Span: graphql.subgraph.operation
      Kind: Client
      Status: message='' code='0'
      Attributes:
        graphql.document.hash: 7148583861642513753
        graphql.operation.type: query
        hive.graphql.subgraph.name: accounts
        hive.kind: graphql.subgraph.operation
        target: hive-router
    "
    );

    insta::assert_snapshot!(
      http_inflight_span,
      @r"
    Span: http.inflight
      Kind: Internal
      Status: message='' code='1'
      Attributes:
        hive.inflight.key: [random]
        hive.inflight.role: leader
        hive.kind: http.inflight
        http.request.body.size: 23
        http.request.method: POST
        http.response.body.size: 86
        http.response.status_code: 200
        network.protocol.version: 1.1
        server.address: [address]
        server.port: [port]
        target: hive-router
        url.full: http://[address]:[port]/accounts
        url.path: /accounts
        url.scheme: http
    "
    );

    insta::assert_snapshot!(
      http_client_span,
      @r"
    Span: http.client
      Kind: Client
      Status: message='' code='1'
      Attributes:
        hive.kind: http.client
        http.request.body.size: 23
        http.request.method: POST
        http.response.body.size: 86
        http.response.status_code: 200
        network.protocol.version: 1.1
        server.address: [address]
        server.port: [port]
        target: hive-router
        url.full: http://[address]:[port]/accounts
        url.path: /accounts
        url.scheme: http
    "
    );
}

/// Verify OTLP exporters do not export telemetry when disabled
#[ntex::test]
async fn test_otlp_disabled() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_grpc_endpoint = otlp_collector.grpc_endpoint();
    let otlp_http_endpoint = otlp_collector.http_traces_endpoint();

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {supergraph_path}

          telemetry:
            tracing:
              exporters:
                - kind: otlp
                  endpoint: {otlp_grpc_endpoint}
                  protocol: grpc
                  enabled: false
                  batch_processor:
                    scheduled_delay: 50ms
                    max_export_timeout: 2s
                - kind: otlp
                  endpoint: {otlp_http_endpoint}
                  enabled: false
                  protocol: http
                  batch_processor:
                    scheduled_delay: 50ms
                    max_export_timeout: 2s
      "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    let res = router
        .send_graphql_request("{ users { id } }", None, None)
        .await;

    assert!(res.status().is_success());

    // Wait for exports to be sent
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert_eq!(
        otlp_collector.is_empty().await,
        true,
        "Expected no traces to be exported"
    );
}

/// Verify custom headers are sent with HTTP OTLP requests
#[ntex::test]
async fn test_otlp_http_headers() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_traces_endpoint();

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {supergraph_path}

          telemetry:
            tracing:
              exporters:
                - kind: otlp
                  endpoint: {otlp_endpoint}
                  protocol: http
                  http:
                    headers:
                      custom-header: custom-value
                  batch_processor:
                    scheduled_delay: 50ms
                    max_export_timeout: 2s
      "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    let res = router
        .send_graphql_request("{ users { id } }", None, None)
        .await;

    assert!(res.status().is_success());

    // Wait for exports
    otlp_collector.wait_for_traces_count(1).await;

    let first_request = otlp_collector
        .request_at(0)
        .await
        .expect("Failed to get first request");
    let custom_header = first_request
        .headers
        .iter()
        .find(|(name, _value)| name == "custom-header");
    assert_eq!(
        custom_header,
        Some(&("custom-header".to_string(), "custom-value".to_string())),
        "Custom header not found in request headers"
    );
}

/// Verify custom metadata is sent with gRPC OTLP requests
#[ntex::test]
async fn test_otlp_grpc_metadata() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.grpc_endpoint();

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {supergraph_path}

          telemetry:
            tracing:
              exporters:
                - kind: otlp
                  endpoint: {otlp_endpoint}
                  protocol: grpc
                  grpc:
                    metadata:
                      custom-header: custom-value
                  batch_processor:
                    scheduled_delay: 50ms
                    max_export_timeout: 2s
      "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    let res = router
        .send_graphql_request("{ users { id } }", None, None)
        .await;

    assert!(res.status().is_success());

    // Wait for exports
    otlp_collector.wait_for_traces_count(1).await;

    let first_request = otlp_collector
        .request_at(0)
        .await
        .expect("Failed to get first request");
    let custom_header = first_request
        .headers
        .iter()
        .find(|(name, _value)| name == "custom-header");
    assert_eq!(
        custom_header,
        Some(&("custom-header".to_string(), "custom-value".to_string())),
        "Custom header not found in request headers"
    );
}

/// Verify cache.hit attributes are reported correctly
#[ntex::test]
async fn test_otlp_cache_hits() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let _insta_settings_guard = otlp_collector.insta_filter_settings().bind_to_scope();
    let otlp_endpoint = otlp_collector.http_traces_endpoint();

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {supergraph_path}

          telemetry:
            tracing:
              exporters:
                - kind: otlp
                  endpoint: {otlp_endpoint}
                  protocol: http
                  batch_processor:
                    scheduled_delay: 50ms
                    max_export_timeout: 2s
      "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    let res = router
        .send_graphql_request("{ users { id } }", None, None)
        .await;
    assert!(res.status().is_success());

    // Wait for exports to be sent
    otlp_collector
        .wait_for_traces_with_span(1, "graphql.validate")
        .await;

    // Should hit the caches
    let res = router
        .send_graphql_request("{ users { id } }", None, None)
        .await;
    assert!(res.status().is_success());

    // Wait for both traces to have all expected spans
    let all_traces = otlp_collector
        .wait_for_traces_with_span(2, "graphql.plan")
        .await;
    let first_trace = all_traces.first().unwrap();
    let second_trace = all_traces.get(1).unwrap();

    let first_parse_span = first_trace.span_by_hive_kind_one("graphql.parse");
    let first_validate_span = first_trace.span_by_hive_kind_one("graphql.validate");
    let first_plan_span = first_trace.span_by_hive_kind_one("graphql.plan");

    let second_parse_span = second_trace.span_by_hive_kind_one("graphql.parse");
    let second_validate_span = second_trace.span_by_hive_kind_one("graphql.validate");
    let second_plan_span = second_trace.span_by_hive_kind_one("graphql.plan");

    fn assert_cache_hit(span: &CollectedSpan) {
        assert_eq!(
            span.attributes.get("cache.hit"),
            Some(&"true".to_string()),
            "Expected cache hit for span '{}'",
            span.name
        );
    }

    fn assert_cache_miss(span: &CollectedSpan) {
        assert_eq!(
            span.attributes.get("cache.hit"),
            Some(&"false".to_string()),
            "Expected cache miss for span '{}'",
            span.name
        );
    }

    assert_cache_miss(first_parse_span);
    assert_cache_miss(first_validate_span);
    assert_cache_miss(first_plan_span);

    assert_cache_hit(second_parse_span);
    assert_cache_hit(second_validate_span);
    assert_cache_hit(second_plan_span);
}

/// Verify cache.hit attributes are reported correctly
#[ntex::test]
async fn test_otlp_no_trace_id_collision() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_traces_endpoint();

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {supergraph_path}

          telemetry:
            tracing:
              exporters:
                - kind: otlp
                  endpoint: {otlp_endpoint}
                  protocol: http
                  batch_processor:
                    scheduled_delay: 50ms
                    max_export_timeout: 2s
      "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    futures::future::join_all(vec![
        router.send_graphql_request("{ users { id } }", None, None),
        router.send_graphql_request("{ users { id } }", None, None),
        router.send_graphql_request("{ users { id } }", None, None),
    ])
    .await;

    // Wait for exports to be sent
    let all_traces = otlp_collector.wait_for_traces_count(3).await;
    let first_trace = all_traces.first().unwrap();
    let second_trace = all_traces.get(1).unwrap();
    let third_trace = all_traces.get(2).unwrap();

    assert_ne!(first_trace.id, second_trace.id);
    assert_ne!(second_trace.id, third_trace.id);
    assert_ne!(first_trace.id, third_trace.id);
}
