use sonic_rs::json;

use crate::testkit::{
    otel::OtlpCollector, some_header_map, ResponseLike, TestRouter, TestSubgraphs,
};

/// Verify only deprecated attributes are emitted for deprecated mode
#[ntex::test]
async fn test_deprecated_span_attributes() {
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
              instrumentation:
                spans:
                  mode: deprecated
              propagation:
                trace_context: true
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
        http.flavor: 1.1
        http.host: localhost
        http.method: POST
        http.request_content_length: 45
        http.response_content_length: 86
        http.route: /graphql
        http.scheme: http
        http.status_code: 200
        http.target: /graphql
        http.url: /graphql
        network.peer.address: [address]
        network.peer.port: [port]
        router.request_id: [request_id]
        server.port: [port]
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
        http.flavor: 1.1
        http.method: POST
        http.request_content_length: 23
        http.response_content_length: 86
        http.status_code: 200
        http.url: http://[address]:[port]/accounts
        net.peer.name: [address]
        net.peer.port: [port]
        target: hive-router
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
        http.flavor: 1.1
        http.method: POST
        http.request_content_length: 23
        http.response_content_length: 86
        http.status_code: 200
        http.url: http://[address]:[port]/accounts
        net.peer.name: [address]
        net.peer.port: [port]
        target: hive-router
        url.path: /accounts
        url.scheme: http
    "
    );
}

/// Verify both spec-compliant and deprecated attributes are emitted for spec_and_deprecated mode
#[ntex::test]
async fn test_spec_and_deprecated_span_attributes() {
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
              instrumentation:
                spans:
                  mode: spec_and_deprecated
              propagation:
                trace_context: true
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
        http.flavor: 1.1
        http.host: localhost
        http.method: POST
        http.request.body.size: 45
        http.request.method: POST
        http.request_content_length: 45
        http.response.body.size: 86
        http.response.status_code: 200
        http.response_content_length: 86
        http.route: /graphql
        http.scheme: http
        http.status_code: 200
        http.target: /graphql
        http.url: /graphql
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
      http_inflight_span,
      @r"
    Span: http.inflight
      Kind: Internal
      Status: message='' code='1'
      Attributes:
        hive.inflight.key: [random]
        hive.inflight.role: leader
        hive.kind: http.inflight
        http.flavor: 1.1
        http.method: POST
        http.request.body.size: 23
        http.request.method: POST
        http.request_content_length: 23
        http.response.body.size: 86
        http.response.status_code: 200
        http.response_content_length: 86
        http.status_code: 200
        http.url: http://[address]:[port]/accounts
        net.peer.name: [address]
        net.peer.port: [port]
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
        http.flavor: 1.1
        http.method: POST
        http.request.body.size: 23
        http.request.method: POST
        http.request_content_length: 23
        http.response.body.size: 86
        http.response.status_code: 200
        http.response_content_length: 86
        http.status_code: 200
        http.url: http://[address]:[port]/accounts
        net.peer.name: [address]
        net.peer.port: [port]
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

/// Verify both spec-compliant and deprecated attributes are emitted for spec_and_deprecated mode
#[ntex::test]
async fn test_http_route_attribute_is_low_cardinality() {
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

          http:
            graphql_endpoint: /{{tenant}}/graphql

          telemetry:
            tracing:
              instrumentation:
                spans:
                  mode: spec_and_deprecated
              propagation:
                trace_context: true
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
        .send_post_request(
            "/test/graphql",
            json!({
              "query": "{ users { id } }"
            }),
            None,
        )
        .await;

    assert!(res.status().is_success());

    // Wait for exports to be sent
    let http_server_span = otlp_collector
        .wait_for_span_by_hive_kind_one("http.server")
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
        http.flavor: 1.1
        http.host: localhost
        http.method: POST
        http.request.body.size: 28
        http.request.method: POST
        http.request_content_length: 28
        http.response.body.size: 86
        http.response.status_code: 200
        http.response_content_length: 86
        http.route: /{tenant}/graphql
        http.scheme: http
        http.status_code: 200
        http.target: /test/graphql
        http.url: /test/graphql
        network.peer.address: [address]
        network.peer.port: [port]
        network.protocol.version: 1.1
        router.request_id: [request_id]
        server.address: localhost
        server.port: [port]
        target: hive-router
        url.full: /test/graphql
        url.path: /test/graphql
        url.scheme: http
    "
    );
}

/// The variables of a GET request are in its query string, which no attribute has,
/// under its current or its deprecated name
#[ntex::test]
async fn test_get_variables_are_not_in_server_span() {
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
              instrumentation:
                spans:
                  mode: spec_and_deprecated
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

    // query($id: ID!) { user(id: $id) { id } } with {"id":"s3cret"}
    let res = router
        .serv()
        .get(
            "/graphql?query=query(%24id%3A%20ID!)%20%7B%20user(id%3A%20%24id)%20%7B%20id%20%7D%20%7D\
             &variables=%7B%22id%22%3A%22s3cret%22%7D",
        )
        .send()
        .await
        .expect("failed to send the GET request");
    assert!(res.status().is_success());

    let http_server_span = otlp_collector
        .wait_for_span_by_hive_kind_one("http.server")
        .await;

    for name in ["url.full", "http.url", "url.path", "http.target"] {
        assert_eq!(
            http_server_span.attributes.get(name).map(String::as_str),
            Some("/graphql"),
            "{name}"
        );
    }
    for (name, value) in &http_server_span.attributes {
        assert!(!value.contains("s3cret"), "{name} = {value}");
    }
}

/// Verify default client identification
#[ntex::test]
async fn test_default_client_identification() {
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
        .send_graphql_request(
            "{ users { id } }",
            None,
            some_header_map!(
                http::header::HeaderName::from_static("graphql-client-name") => "e2e",
                http::header::HeaderName::from_static("graphql-client-version") => "tests"
            ),
        )
        .await;

    assert!(res.status().is_success());

    // Wait for exports
    let operation_span = otlp_collector
        .wait_for_span_by_hive_kind_one("graphql.operation")
        .await;

    insta::assert_snapshot!(
      operation_span,
      @r"
    Span: graphql.operation
      Kind: Server
      Status: message='' code='0'
      Attributes:
        graphql.document.hash: 6258881170828510919
        graphql.operation.type: query
        hive.client.name: e2e
        hive.client.version: tests
        hive.graphql.operation.hash: e92177e49c0010d4e52929531ebe30c9
        hive.kind: graphql.operation
        hive.supergraph.name: default
        target: hive-router
    "
    );
}

/// Verify custom client identification
#[ntex::test]
async fn test_custom_client_identification() {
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
            client_identification:
              name_header: "x-client-name"
              version_header: "x-client-version"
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
        .send_graphql_request(
            "{ users { id } }",
            None,
            some_header_map!(
                http::header::HeaderName::from_static("x-client-name") => "e2e",
                http::header::HeaderName::from_static("x-client-version") => "tests"
            ),
        )
        .await;

    assert!(res.status().is_success());

    // Wait for exports
    let operation_span = otlp_collector
        .wait_for_span_by_hive_kind_one("graphql.operation")
        .await;

    insta::assert_snapshot!(
      operation_span,
      @r"
    Span: graphql.operation
      Kind: Server
      Status: message='' code='0'
      Attributes:
        graphql.document.hash: 6258881170828510919
        graphql.operation.type: query
        hive.client.name: e2e
        hive.client.version: tests
        hive.graphql.operation.hash: e92177e49c0010d4e52929531ebe30c9
        hive.kind: graphql.operation
        hive.supergraph.name: default
        target: hive-router
    "
    );
}

#[ntex::test]
async fn request_id_span_attribute_from_logging_header_correlation() {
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

    let res = router
        .send_graphql_request(
            "{ users { id } }",
            None,
            some_header_map!(
                http::header::HeaderName::from_static("x-request-id") => "e2e-test-request-id"
            ),
        )
        .await;

    assert!(res.status().is_success());

    let http_server_span = otlp_collector
        .wait_for_span_by_hive_kind_one("http.server")
        .await;

    assert_eq!(
        http_server_span.attributes.get("router.request_id"),
        Some(&"e2e-test-request-id".to_string()),
        "Expected the 'router.request_id' span attribute to match the incoming 'x-request-id' header"
    );
}

/// Verify a request-id is generated and attached to the root HTTP server span
/// even when the client does not send a correlation header
#[ntex::test]
async fn request_id_span_attribute_auto_generated_from_logging_header_correlation() {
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

    let res = router
        .send_graphql_request("{ users { id } }", None, None)
        .await;

    assert!(res.status().is_success());

    let http_server_span = otlp_collector
        .wait_for_span_by_hive_kind_one("http.server")
        .await;

    let request_id = http_server_span
        .attributes
        .get("router.request_id")
        .expect("Expected a 'router.request_id' span attribute to be set");

    assert!(
        !request_id.is_empty(),
        "Expected a non-empty auto-generated request id"
    );
}

/// Verify default resource attributes
#[ntex::test]
async fn test_default_resource_attributes() {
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

    let res = router
        .send_graphql_request("{ users { id } }", None, None)
        .await;

    assert!(res.status().is_success());

    // Wait for exports
    let all_traces = otlp_collector.wait_for_traces_count(1).await;
    let trace = all_traces.first().unwrap();

    let resource_attributes = trace.merged_resource_attributes();

    assert_eq!(
        resource_attributes.get("service.name"),
        Some(&"hive-router".to_string()),
        "Expected 'service.name' resource attribute to be 'hive-router'"
    );

    assert_eq!(
        resource_attributes.get("telemetry.sdk.language"),
        Some(&"rust".to_string()),
        "Expected 'telemetry.sdk.language' resource attribute to be 'rust'"
    );

    assert_eq!(
        resource_attributes.get("telemetry.sdk.name"),
        Some(&"opentelemetry".to_string()),
        "Expected 'telemetry.sdk.name' resource attribute to be 'opentelemetry'"
    );
}

/// Verify custom resource attributes
#[ntex::test]
async fn test_custom_resource_attributes() {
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
            resource:
              attributes:
                custom.foo: bar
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

    // Wait for exports
    let all_traces = otlp_collector.wait_for_traces_count(1).await;
    let trace = all_traces.first().unwrap();

    let resource_attributes = trace.merged_resource_attributes();

    assert_eq!(
        resource_attributes.get("custom.foo"),
        Some(&"bar".to_string()),
        "Expected 'custom.foo' resource attribute to be 'bar'"
    );
}

/// A forwarded operation name is on the subgraph span, with the request's own operation type
#[ntex::test]
async fn subgraph_span_has_the_forwarded_operation_name() {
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

          traffic_shaping:
            all:
              forward_operation_name: true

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
        .send_graphql_request("query Users { users { id } }", None, None)
        .await;
    assert!(res.status().is_success());

    let span = otlp_collector
        .wait_for_span_by_hive_kind_one("graphql.subgraph.operation")
        .await;
    let span = span.to_string();
    assert!(span.contains("graphql.operation.name: Users__2"), "{span}");
    assert!(span.contains("graphql.operation.type: query"), "{span}");
}

/// An empty body is checked after the subgraph http hooks, and its error code still lands
/// on the http.client span, even with a 200
#[ntex::test]
async fn test_empty_subgraph_body_sets_error_type_on_http_client_span() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.grpc_endpoint();

    let subgraphs = TestSubgraphs::builder()
        .with_on_request(|req| {
            req.path.contains("accounts").then(|| ResponseLike {
                status: axum::http::StatusCode::OK,
                headers: http::HeaderMap::new(),
                body: Some(bytes::Bytes::new()),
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
    router
        .send_graphql_request("{ users { id } }", None, None)
        .await;

    let span = otlp_collector
        .wait_for_span_by_hive_kind_one("http.client")
        .await;

    assert_eq!(
        span.attributes.get("error.type").map(String::as_str),
        Some("SUBGRAPH_RESPONSE_BODY_EMPTY"),
        "{span}"
    );
}
