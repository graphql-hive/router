use std::collections::BTreeSet;
use std::time::Duration;

use futures::{stream::FuturesUnordered, StreamExt};

use crate::testkit::{
    otel::{CollectedMetrics, OtlpCollector},
    ClientResponseExt, TestRouter, TestSubgraphs,
};
use hive_router::telemetry::metrics::catalog::{labels, labels_for, names, values};
use hive_router::{
    async_trait, plugins::hooks::on_graphql_error::OnGraphQLErrorHookPayload,
    plugins::hooks::on_graphql_error::OnGraphQLErrorHookResult,
    plugins::hooks::on_plugin_init::OnPluginInitPayload,
    plugins::hooks::on_plugin_init::OnPluginInitResult, plugins::plugin_trait::RouterPlugin,
};
use sonic_rs::json;
use tempfile::NamedTempFile;

async fn wait_for_metrics_export() {
    tokio::time::sleep(Duration::from_millis(500)).await;
}

fn assert_counter_eq(
    metrics: &CollectedMetrics,
    name: &str,
    attrs: &[(&str, &str)],
    expected: f64,
) {
    let count = metrics.latest_counter(name, attrs);
    assert_eq!(
        count, expected,
        "Expected {name} counter to be {expected}, got {count}"
    );
}

fn assert_histogram_count(
    metrics: &CollectedMetrics,
    name: &str,
    attrs: &[(&str, &str)],
    expected_count: u64,
) {
    let (count, sum) = metrics.latest_histogram_count_sum(name, attrs);
    assert_eq!(
        count, expected_count,
        "Expected {name} count to be {expected_count}, got {count}"
    );
    assert!(sum > 0.0, "Expected {name} sum to be > 0, got {sum}");
}

fn assert_metric_has_attrs(metrics: &CollectedMetrics, name: &str, ignore: &[&str]) {
    let actual = metrics.latest_attribute_names(name);
    let expected: BTreeSet<String> = labels_for(name)
        .unwrap_or_else(|| panic!("No labels defined for metric {name}"))
        .iter()
        .filter(|label| !ignore.contains(label))
        .map(|label| label.to_string())
        .collect();
    for attr in expected {
        assert!(
            actual.contains(&attr),
            "Missing attribute {attr} for metric {name}"
        );
    }
}

/// Ensures OTLP metric export works end-to-end for GraphQL traffic.
///
/// This also validates cache duration behavior by asserting a miss on the first request and
/// a hit on the second request for all cache layers.
#[ntex::test]
async fn test_otlp_http_metrics_export_with_graphql_request() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    router
        .send_graphql_request("{ users { id } }", None, None)
        .await;

    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;

    let attrs_miss = [(labels::RESULT, values::CacheResult::Miss.as_str())];

    assert_histogram_count(&metrics, names::PARSE_CACHE_DURATION, &attrs_miss, 1);
    assert_histogram_count(&metrics, names::VALIDATE_CACHE_DURATION, &attrs_miss, 1);
    assert_histogram_count(&metrics, names::NORMALIZE_CACHE_DURATION, &attrs_miss, 1);
    assert_histogram_count(&metrics, names::PLAN_CACHE_DURATION, &attrs_miss, 1);

    router
        .send_graphql_request("{ users { id } }", None, None)
        .await;

    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;
    let attrs_hit = [(labels::RESULT, values::CacheResult::Hit.as_str())];

    assert_histogram_count(&metrics, names::PARSE_CACHE_DURATION, &attrs_hit, 1);
    assert_histogram_count(&metrics, names::VALIDATE_CACHE_DURATION, &attrs_hit, 1);
    assert_histogram_count(&metrics, names::NORMALIZE_CACHE_DURATION, &attrs_hit, 1);
    assert_histogram_count(&metrics, names::PLAN_CACHE_DURATION, &attrs_hit, 1);

    let no_attrs: [(&str, &str); 0] = [];
    assert_histogram_count(&metrics, names::PARSE_CACHE_DURATION, &no_attrs, 2);
    assert_histogram_count(&metrics, names::VALIDATE_CACHE_DURATION, &no_attrs, 2);
    assert_histogram_count(&metrics, names::NORMALIZE_CACHE_DURATION, &no_attrs, 2);
    assert_histogram_count(&metrics, names::PLAN_CACHE_DURATION, &no_attrs, 2);
}

#[ntex::test]
async fn test_otlp_persisted_documents_failure_and_missing_id_counters() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let manifest = NamedTempFile::new().expect("failed to create temp persisted manifest");
    std::fs::write(
        manifest.path(),
        sonic_rs::to_string(&sonic_rs::json!({
            "sha256:known": "{ topProducts { name } }"
        }))
        .expect("failed to serialize manifest"),
    )
    .expect("failed to write manifest");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          persisted_documents:
            enabled: true
            require_id: true
            storage:
              type: file
              path: "{}"

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 50ms
      "#,
            supergraph_path.to_str().unwrap(),
            manifest.path().display(),
            otlp_endpoint
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    // Missing id request.
    let _ = router
        .send_post_request("/graphql", sonic_rs::json!({}), None)
        .await;

    // Resolve failure request.
    let _ = router
        .send_post_request(
            "/graphql",
            sonic_rs::json!({ "documentId": "sha256:not-found" }),
            None,
        )
        .await;

    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;
    let no_attrs: [(&str, &str); 0] = [];

    assert_counter_eq(
        &metrics,
        names::PERSISTED_DOCUMENTS_EXTRACT_MISSING_ID_TOTAL,
        &no_attrs,
        1.0,
    );
    assert_counter_eq(
        &metrics,
        names::PERSISTED_DOCUMENTS_STORAGE_FAILURES_TOTAL,
        &no_attrs,
        1.0,
    );
}

#[ntex::test]
async fn test_otlp_cache_size_metrics_exported_as_gauges() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    router
        .send_graphql_request("{ users { id } }", None, None)
        .await;

    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;
    let no_attrs: [(&str, &str); 0] = [];

    assert!(
        metrics.has_gauge(names::PARSE_CACHE_SIZE, &no_attrs),
        "Expected {} gauge series to be exported",
        names::PARSE_CACHE_SIZE
    );
    assert!(
        metrics.has_gauge(names::VALIDATE_CACHE_SIZE, &no_attrs),
        "Expected {} gauge series to be exported",
        names::VALIDATE_CACHE_SIZE
    );
    assert!(
        metrics.has_gauge(names::NORMALIZE_CACHE_SIZE, &no_attrs),
        "Expected {} gauge series to be exported",
        names::NORMALIZE_CACHE_SIZE
    );
    assert!(
        metrics.has_gauge(names::PLAN_CACHE_SIZE, &no_attrs),
        "Expected {} gauge series to be exported",
        names::PLAN_CACHE_SIZE
    );
}

/// Ensures HTTP server semconv metrics are emitted for GraphQL requests.
///
/// Happy-path assertions verify GraphQL labels are present and `error.type` is omitted.
#[ntex::test]
async fn test_otlp_http_server_semconv_metrics_for_graphql_handler() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    router
        .send_graphql_request("query UsersQuery { users { id } }", None, None)
        .await;

    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;
    let attrs = [
        (labels::HTTP_REQUEST_METHOD, "POST"),
        (labels::HTTP_ROUTE, "/graphql"),
        (labels::HTTP_RESPONSE_STATUS_CODE, "200"),
        (labels::GRAPHQL_OPERATION_NAME, "UsersQuery"),
        (labels::GRAPHQL_OPERATION_TYPE, "query"),
        (
            labels::GRAPHQL_RESPONSE_STATUS,
            values::GraphQLResponseStatus::Ok.as_str(),
        ),
    ];

    assert_histogram_count(&metrics, names::HTTP_SERVER_REQUEST_DURATION, &attrs, 1);
    assert_histogram_count(&metrics, names::HTTP_SERVER_REQUEST_BODY_SIZE, &attrs, 1);
    assert_histogram_count(&metrics, names::HTTP_SERVER_RESPONSE_BODY_SIZE, &attrs, 1);
    assert_counter_eq(&metrics, names::HTTP_SERVER_ACTIVE_REQUESTS, &[], 0.0);

    let attrs = metrics.latest_attribute_names(names::HTTP_SERVER_REQUEST_DURATION);
    assert!(
        !attrs.contains(labels::ERROR_TYPE),
        "Expected {} to be absent on happy path",
        labels::ERROR_TYPE
    );
}

/// Ensures the router overhead metrics split a request into "waiting on subgraphs" and
/// "router work", and that parallel subgraph waits are counted once (union), not summed.
///
/// Both subgraphs answer after `SUBGRAPH_DELAY`; the query fans out to them in parallel, so the
/// external wait must be about one delay (not two) and the overhead must exclude it entirely.
#[ntex::test]
async fn test_otlp_router_overhead_excludes_union_of_parallel_subgraph_waits() {
    const SUBGRAPH_DELAY: Duration = Duration::from_millis(400);

    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let subgraphs = TestSubgraphs::builder()
        .with_delay(SUBGRAPH_DELAY)
        .build()
        .start()
        .await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    // `users` lives in accounts and `topProducts` in products: two parallel subgraph fetches.
    let response = router
        .send_graphql_request(
            "query ParallelQuery { users { id } topProducts { upc } }",
            None,
            None,
        )
        .await;
    assert_eq!(response.status(), ntex::http::StatusCode::OK);

    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;
    let attrs = [
        (labels::HTTP_ROUTE, "/graphql"),
        (labels::GRAPHQL_OPERATION_NAME, "ParallelQuery"),
        (labels::GRAPHQL_OPERATION_TYPE, "query"),
        (
            labels::GRAPHQL_RESPONSE_STATUS,
            values::GraphQLResponseStatus::Ok.as_str(),
        ),
        (labels::SUPERGRAPH_NAME, "default"),
    ];

    // Two subgraph calls were made, each waiting for the full delay...
    let (client_count, client_sum) =
        metrics.latest_histogram_count_sum(names::HTTP_CLIENT_REQUEST_DURATION, &[]);
    assert_eq!(client_count, 2, "expected two subgraph requests");
    assert!(
        client_sum >= 2.0 * SUBGRAPH_DELAY.as_secs_f64(),
        "expected the summed subgraph durations to cover both delays, got {client_sum}s"
    );

    // ...but the request waited on them concurrently, so the union is about one delay.
    let (wait_count, wait_sum) =
        metrics.latest_histogram_count_sum(names::REQUEST_EXTERNAL_WAIT_DURATION, &attrs);
    assert_eq!(wait_count, 1);
    assert!(
        wait_sum >= SUBGRAPH_DELAY.as_secs_f64(),
        "external wait {wait_sum}s should cover the subgraph delay"
    );
    assert!(
        wait_sum < 2.0 * SUBGRAPH_DELAY.as_secs_f64() - 0.1,
        "external wait {wait_sum}s should be a union of the parallel waits, not their sum"
    );

    let (total_count, total_sum) =
        metrics.latest_histogram_count_sum(names::HTTP_SERVER_REQUEST_DURATION, &attrs);
    assert_eq!(total_count, 1);

    let (overhead_count, overhead_sum) =
        metrics.latest_histogram_count_sum(names::REQUEST_OVERHEAD_DURATION, &attrs);
    assert_eq!(overhead_count, 1);
    assert!(
        overhead_sum < 0.2,
        "router overhead {overhead_sum}s should not include the subgraph delay"
    );
    // overhead = duration - external wait (modulo the microseconds between the two reads)
    assert!(
        (total_sum - wait_sum - overhead_sum).abs() < 0.01,
        "duration {total_sum}s should equal wait {wait_sum}s + overhead {overhead_sum}s"
    );

    let attrs = metrics.latest_attribute_names(names::REQUEST_OVERHEAD_DURATION);
    for transport_attr in [
        labels::HTTP_REQUEST_METHOD,
        labels::HTTP_RESPONSE_STATUS_CODE,
        labels::ERROR_TYPE,
    ] {
        assert!(
            !attrs.contains(transport_attr),
            "Expected {transport_attr} to be absent from {}",
            names::REQUEST_OVERHEAD_DURATION
        );
    }
}

/// Ensures a persisted document fetched from the Hive CDN on a cache miss counts as external
/// wait rather than router overhead, and that the cached second lookup does not.
#[ntex::test]
async fn test_otlp_router_overhead_excludes_hive_cdn_persisted_document_fetch() {
    const CDN_DELAY: Duration = Duration::from_millis(400);
    let doc_id = "app~1.0.0~overhead-doc";
    let cdn_path = "/apps/app/1.0.0/overhead-doc";

    let mut cdn = mockito::Server::new_async().await;
    let cdn_host = cdn.host_with_port();
    let cdn_hit = cdn
        .mock("GET", cdn_path)
        .expect(1)
        .with_status(200)
        .with_header("content-type", "text/plain")
        // mockito serves the body on its own thread, so a blocking sleep here only delays
        // the CDN response and does not stall the router's runtime.
        .with_chunked_body(|w| {
            std::thread::sleep(CDN_DELAY);
            w.write_all(b"query PersistedQuery { topProducts { name } }")
        })
        .create();

    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let subgraphs = TestSubgraphs::builder().build().start().await;
    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          persisted_documents:
            enabled: true
            require_id: true
            storage:
              type: hive
              endpoint: http://{cdn_host}
              key: dummy_key
              retry_policy:
                max_retries: 0

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    // First request: cache miss, fetched from the (slow) CDN.
    let response = router
        .send_post_request("/graphql", json!({ "documentId": doc_id }), None)
        .await;
    assert_eq!(response.status(), ntex::http::StatusCode::OK);
    wait_for_metrics_export().await;

    let attrs = [(labels::GRAPHQL_OPERATION_NAME, "PersistedQuery")];
    let metrics = otlp_collector.metrics_view().await;
    let (wait_count, wait_sum) =
        metrics.latest_histogram_count_sum(names::REQUEST_EXTERNAL_WAIT_DURATION, &attrs);
    let (overhead_count, overhead_sum) =
        metrics.latest_histogram_count_sum(names::REQUEST_OVERHEAD_DURATION, &attrs);
    assert_eq!((wait_count, overhead_count), (1, 1));
    assert!(
        wait_sum >= CDN_DELAY.as_secs_f64(),
        "external wait {wait_sum}s should cover the CDN fetch"
    );
    assert!(
        overhead_sum < 0.2,
        "router overhead {overhead_sum}s should not include the CDN fetch"
    );

    // Second request: served from the SDK cache, no CDN round-trip to wait on.
    let response = router
        .send_post_request("/graphql", json!({ "documentId": doc_id }), None)
        .await;
    assert_eq!(response.status(), ntex::http::StatusCode::OK);
    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;
    let (wait_count, wait_sum_after) =
        metrics.latest_histogram_count_sum(names::REQUEST_EXTERNAL_WAIT_DURATION, &attrs);
    assert_eq!(wait_count, 2);
    assert!(
        wait_sum_after - wait_sum < 0.2,
        "cached lookup added {}s of external wait; only the subgraph call should remain",
        wait_sum_after - wait_sum
    );

    cdn_hit.assert();
}

/// Ensures HTTP client semconv metrics are emitted for outbound subgraph requests.
///
/// Happy-path assertions verify `graphql.response.status=ok` and absence of `error.type`.
#[ntex::test]
async fn test_otlp_http_client_semconv_metrics_for_subgraph_request() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
                  temporality: cumulative
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    router
        .send_graphql_request("{ users { id } }", None, None)
        .await;

    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;
    let attrs = [
        (labels::HTTP_REQUEST_METHOD, "POST"),
        (
            labels::GRAPHQL_RESPONSE_STATUS,
            values::GraphQLResponseStatus::Ok.as_str(),
        ),
    ];

    assert_histogram_count(&metrics, names::HTTP_CLIENT_REQUEST_DURATION, &attrs, 1);
    assert_histogram_count(&metrics, names::HTTP_CLIENT_REQUEST_BODY_SIZE, &attrs, 1);
    assert_histogram_count(&metrics, names::HTTP_CLIENT_RESPONSE_BODY_SIZE, &attrs, 1);
    assert_counter_eq(&metrics, names::HTTP_CLIENT_ACTIVE_REQUESTS, &[], 0.0);

    let attrs = metrics.latest_attribute_names(names::HTTP_CLIENT_REQUEST_DURATION);
    assert!(
        !attrs.contains(labels::ERROR_TYPE),
        "Expected {} to be absent on happy path",
        labels::ERROR_TYPE
    );
}

/// A subgraph answering with GraphQL errors is an error response in the HTTP client metrics.
#[ntex::test]
async fn test_otlp_http_client_graphql_errors_set_error_status() {
    let supergraph_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("src/issues/supergraph.non-null-root-field.graphql");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
                  temporality: cumulative
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    router
        .send_graphql_request("{ nullableFieldThatErrors }", None, None)
        .await;

    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;
    let attrs = [
        (labels::HTTP_REQUEST_METHOD, "POST"),
        (
            labels::GRAPHQL_RESPONSE_STATUS,
            values::GraphQLResponseStatus::Error.as_str(),
        ),
    ];
    assert_histogram_count(&metrics, names::HTTP_CLIENT_REQUEST_DURATION, &attrs, 1);
}

/// Ensures every declared metric exposes its expected attribute keys on a non-happy path.
///
/// We intentionally use a path where error labels may appear to validate the full catalog shape.
#[ntex::test]
async fn test_otlp_all_metrics_path_attribute_names() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .build()
        .start()
        .await;

    router
        .send_graphql_request("{ users { id } }", None, None)
        .await;

    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;

    for (name, ignore) in [
        (names::SUPERGRAPH_POLL_DURATION, &[][..]),
        (names::SUPERGRAPH_PROCESS_DURATION, &[][..]),
        (names::SUPERGRAPH_POLL_TOTAL, &[][..]),
        (
            names::HTTP_SERVER_REQUEST_DURATION,
            &[labels::ERROR_TYPE][..],
        ),
        (names::REQUEST_OVERHEAD_DURATION, &[][..]),
        (names::REQUEST_EXTERNAL_WAIT_DURATION, &[][..]),
        (
            names::HTTP_SERVER_REQUEST_BODY_SIZE,
            &[labels::ERROR_TYPE][..],
        ),
        (
            names::HTTP_SERVER_RESPONSE_BODY_SIZE,
            &[labels::ERROR_TYPE][..],
        ),
        (
            names::HTTP_SERVER_ACTIVE_REQUESTS,
            &[labels::ERROR_TYPE][..],
        ),
        (
            names::HTTP_CLIENT_REQUEST_DURATION,
            &[labels::HTTP_RESPONSE_STATUS_CODE][..],
        ),
        (
            names::HTTP_CLIENT_REQUEST_BODY_SIZE,
            &[labels::HTTP_RESPONSE_STATUS_CODE][..],
        ),
        (
            names::HTTP_CLIENT_RESPONSE_BODY_SIZE,
            &[labels::HTTP_RESPONSE_STATUS_CODE][..],
        ),
        (
            names::HTTP_CLIENT_ACTIVE_REQUESTS,
            &[labels::HTTP_RESPONSE_STATUS_CODE][..],
        ),
        (names::PARSE_CACHE_REQUESTS_TOTAL, &[][..]),
        (names::PARSE_CACHE_DURATION, &[][..]),
        (names::PARSE_CACHE_SIZE, &[][..]),
        (names::VALIDATE_CACHE_REQUESTS_TOTAL, &[][..]),
        (names::VALIDATE_CACHE_DURATION, &[][..]),
        (names::VALIDATE_CACHE_SIZE, &[][..]),
        (names::NORMALIZE_CACHE_REQUESTS_TOTAL, &[][..]),
        (names::NORMALIZE_CACHE_DURATION, &[][..]),
        (names::NORMALIZE_CACHE_SIZE, &[][..]),
        (names::PLAN_CACHE_REQUESTS_TOTAL, &[][..]),
        (names::PLAN_CACHE_DURATION, &[][..]),
        (names::PLAN_CACHE_SIZE, &[][..]),
        (names::PERSISTED_DOCUMENTS_STORAGE_FAILURES_TOTAL, &[][..]),
        (names::PERSISTED_DOCUMENTS_EXTRACT_MISSING_ID_TOTAL, &[][..]),
    ] {
        assert_metric_has_attrs(&metrics, name, ignore);
    }
}

/// Ensures metric attribute keys remain correct on happy path and error-only signals stay absent.
#[ntex::test]
async fn test_otlp_all_metrics_happy_path_attribute_names() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    router
        .send_graphql_request("{ users { id } }", None, None)
        .await;

    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;

    assert!(
        !metrics.has_counter(names::GRAPHQL_ERRORS_TOTAL, &[]),
        "Expected {} to be absent on happy path",
        names::GRAPHQL_ERRORS_TOTAL
    );

    for (name, ignore) in [
        (names::SUPERGRAPH_POLL_DURATION, &[][..]),
        (names::SUPERGRAPH_PROCESS_DURATION, &[][..]),
        (names::SUPERGRAPH_POLL_TOTAL, &[][..]),
        (
            names::HTTP_SERVER_REQUEST_DURATION,
            &[labels::ERROR_TYPE][..],
        ),
        (names::REQUEST_OVERHEAD_DURATION, &[][..]),
        (names::REQUEST_EXTERNAL_WAIT_DURATION, &[][..]),
        (
            names::HTTP_SERVER_REQUEST_BODY_SIZE,
            &[labels::ERROR_TYPE][..],
        ),
        (
            names::HTTP_SERVER_RESPONSE_BODY_SIZE,
            &[labels::ERROR_TYPE][..],
        ),
        (names::HTTP_SERVER_ACTIVE_REQUESTS, &[][..]),
        (
            names::HTTP_CLIENT_REQUEST_DURATION,
            &[labels::ERROR_TYPE][..],
        ),
        (
            names::HTTP_CLIENT_REQUEST_BODY_SIZE,
            &[labels::ERROR_TYPE][..],
        ),
        (
            names::HTTP_CLIENT_RESPONSE_BODY_SIZE,
            &[labels::ERROR_TYPE][..],
        ),
        (names::HTTP_CLIENT_ACTIVE_REQUESTS, &[][..]),
        (names::PARSE_CACHE_REQUESTS_TOTAL, &[][..]),
        (names::PARSE_CACHE_DURATION, &[][..]),
        (names::PARSE_CACHE_SIZE, &[][..]),
        (names::VALIDATE_CACHE_REQUESTS_TOTAL, &[][..]),
        (names::VALIDATE_CACHE_DURATION, &[][..]),
        (names::VALIDATE_CACHE_SIZE, &[][..]),
        (names::NORMALIZE_CACHE_REQUESTS_TOTAL, &[][..]),
        (names::NORMALIZE_CACHE_DURATION, &[][..]),
        (names::NORMALIZE_CACHE_SIZE, &[][..]),
        (names::PLAN_CACHE_REQUESTS_TOTAL, &[][..]),
        (names::PLAN_CACHE_DURATION, &[][..]),
        (names::PLAN_CACHE_SIZE, &[][..]),
        (names::PERSISTED_DOCUMENTS_STORAGE_FAILURES_TOTAL, &[][..]),
        (names::PERSISTED_DOCUMENTS_EXTRACT_MISSING_ID_TOTAL, &[][..]),
    ] {
        assert_metric_has_attrs(&metrics, name, ignore);
    }
}

/// Ensures an instrument can be fully disabled via telemetry instrumentation config.
///
/// The test verifies only the targeted metric is disabled, while related metrics remain enabled.
#[ntex::test]
async fn test_otlp_metric_can_be_disabled_via_instrumentation_config() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
              instrumentation:
                instruments:
                  http.server.request.duration: false
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    router
        .send_graphql_request("{ users { id } }", None, None)
        .await;

    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;
    assert!(
        !metrics.has_histogram(names::HTTP_SERVER_REQUEST_DURATION, &[]),
        "Expected {} histogram to be disabled",
        names::HTTP_SERVER_REQUEST_DURATION
    );
    assert!(
        metrics.has_histogram(names::HTTP_SERVER_REQUEST_BODY_SIZE, &[]),
        "Expected {} histogram to stay enabled",
        names::HTTP_SERVER_REQUEST_BODY_SIZE
    );
}

/// Ensures per-metric attribute opt-out drops only the requested label.
///
/// Metric emission must stay enabled and other labels must still be present.
#[ntex::test]
async fn test_otlp_metric_attribute_can_be_opted_out() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
              instrumentation:
                instruments:
                  http.server.request.duration:
                    attributes:
                      http.route: false
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    router
        .send_graphql_request("{ users { id } }", None, None)
        .await;

    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;

    assert!(
        metrics.has_histogram(names::HTTP_SERVER_REQUEST_DURATION, &[]),
        "Expected {} histogram to stay enabled",
        names::HTTP_SERVER_REQUEST_DURATION
    );

    let attrs = metrics.latest_attribute_names(names::HTTP_SERVER_REQUEST_DURATION);
    assert!(
        !attrs.contains(labels::HTTP_ROUTE),
        "Expected {} attribute to be dropped",
        labels::HTTP_ROUTE
    );

    assert_metric_has_attrs(
        &metrics,
        names::HTTP_SERVER_REQUEST_DURATION,
        &[labels::HTTP_ROUTE, labels::ERROR_TYPE],
    );
}

/// Ensures setting an attribute override to `true` behaves as a no-op.
///
/// This protects config ergonomics so explicit `true` does not alter default behavior.
#[ntex::test]
async fn test_otlp_metric_attribute_true_override_is_noop() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
              instrumentation:
                instruments:
                  http.server.request.duration:
                    attributes:
                      http.route: true
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    router
        .send_graphql_request("{ users { id } }", None, None)
        .await;

    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;

    assert!(
        metrics.has_histogram(names::HTTP_SERVER_REQUEST_DURATION, &[]),
        "Expected {} histogram to stay enabled",
        names::HTTP_SERVER_REQUEST_DURATION
    );

    let attrs = metrics.latest_attribute_names(names::HTTP_SERVER_REQUEST_DURATION);
    assert!(
        attrs.contains(labels::HTTP_ROUTE),
        "Expected {} attribute to remain enabled",
        labels::HTTP_ROUTE
    );

    assert_metric_has_attrs(
        &metrics,
        names::HTTP_SERVER_REQUEST_DURATION,
        &[labels::ERROR_TYPE],
    );
}

/// Ensures parse failures increment GraphQL error counters and set server GraphQL error status.
///
/// This test focuses on GraphQL-layer semantics (`graphql.response.status`) rather than HTTP error
/// classification, which is covered by dedicated HTTP bad-request assertions.
#[ntex::test]
async fn test_otlp_graphql_errors_total_for_parsing_error() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .build()
        .start()
        .await;

    router
        .send_graphql_request("{ users { id }", None, None)
        .await;

    let attrs = [(labels::CODE, "GRAPHQL_PARSE_FAILED")];
    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;
    assert!(
        metrics.has_counter(names::GRAPHQL_ERRORS_TOTAL, &attrs),
        "Expected {} with code=GRAPHQL_PARSE_FAILED to exist",
        names::GRAPHQL_ERRORS_TOTAL
    );
    assert_counter_eq(&metrics, names::GRAPHQL_ERRORS_TOTAL, &attrs, 1.0);

    // Parse failures must be visible as GraphQL-level errors in server HTTP metrics.
    let http_attrs = [
        (labels::HTTP_REQUEST_METHOD, "POST"),
        (labels::HTTP_ROUTE, "/graphql"),
        (
            labels::GRAPHQL_RESPONSE_STATUS,
            values::GraphQLResponseStatus::Error.as_str(),
        ),
    ];
    assert_histogram_count(
        &metrics,
        names::HTTP_SERVER_REQUEST_DURATION,
        &http_attrs,
        1,
    );
}

/// Ensures GraphQL error counters use post-plugin transformed error codes.
#[ntex::test]
async fn test_otlp_graphql_errors_total_uses_post_plugin_error_codes() {
    #[derive(Default)]
    struct TestGraphQLErrorMappingPlugin;

    #[async_trait]
    impl RouterPlugin for TestGraphQLErrorMappingPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_graphql_error_mapping"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        fn on_graphql_error<'req>(
            &self,
            mut payload: OnGraphQLErrorHookPayload<'req>,
        ) -> OnGraphQLErrorHookResult<'req> {
            payload.error.extensions.code = Some("PLUGIN_MAPPED_ERROR".to_string());
            payload.proceed()
        }
    }

    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s

          plugins:
            test_graphql_error_mapping:
              enabled: true
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .register_plugin::<TestGraphQLErrorMappingPlugin>()
        .build()
        .start()
        .await;

    let resp = router
        .send_graphql_request(
            "{ fieldThatDoesNotExistA fieldThatDoesNotExistB }",
            None,
            None,
        )
        .await;
    let body = resp.string_body().await;
    let json: serde_json::Value =
        serde_json::from_str(&body).expect("Response should be valid JSON body");

    let error_count = json["errors"]
        .as_array()
        .map(|errors| errors.len())
        .unwrap_or_default();
    assert!(error_count >= 2, "Expected multiple validation errors");

    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;
    let mapped_attrs = [(labels::CODE, "PLUGIN_MAPPED_ERROR")];

    assert!(
        metrics.has_counter(names::GRAPHQL_ERRORS_TOTAL, &mapped_attrs),
        "Expected {} with code=PLUGIN_MAPPED_ERROR to exist",
        names::GRAPHQL_ERRORS_TOTAL
    );
    assert_counter_eq(
        &metrics,
        names::GRAPHQL_ERRORS_TOTAL,
        &mapped_attrs,
        error_count as f64,
    );

    let legacy_attrs = [(labels::CODE, "GRAPHQL_VALIDATION_FAILED")];
    assert!(
        !metrics.has_counter(names::GRAPHQL_ERRORS_TOTAL, &legacy_attrs),
        "Did not expect legacy pre-plugin code=GRAPHQL_VALIDATION_FAILED",
    );
}

/// Ensures malformed request bodies map to server-side HTTP error labeling.
///
/// This guards that `graphql.response.status=error` and `error.type=400` are emitted together.
#[ntex::test]
async fn test_otlp_http_server_bad_request_sets_graphql_status_and_error_type() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .build()
        .start()
        .await;

    router
        .serv()
        .post(router.graphql_path())
        .header("content-type", "application/json")
        .send_body("{")
        .await
        .expect("failed to send malformed request");

    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;
    let attrs = [
        (labels::HTTP_REQUEST_METHOD, "POST"),
        (labels::HTTP_ROUTE, "/graphql"),
        (labels::HTTP_RESPONSE_STATUS_CODE, "400"),
        (labels::ERROR_TYPE, "400"),
        (
            labels::GRAPHQL_RESPONSE_STATUS,
            values::GraphQLResponseStatus::Error.as_str(),
        ),
    ];

    assert_histogram_count(&metrics, names::HTTP_SERVER_REQUEST_DURATION, &attrs, 1);
}

/// Ensures subgraph transport failures are labeled as client GraphQL errors.
///
/// This verifies `graphql.response.status=error`, transport `error.type`, and no
/// `http.response.status_code` when no HTTP response was received from the subgraph.
#[ntex::test]
async fn test_otlp_http_client_transport_failure_sets_graphql_status_and_error_type() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .build()
        .start()
        .await;

    router
        .send_graphql_request("{ users { id } }", None, None)
        .await;

    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;

    let attrs_request_failure = [
        (labels::HTTP_REQUEST_METHOD, "POST"),
        (
            labels::GRAPHQL_RESPONSE_STATUS,
            values::GraphQLResponseStatus::Error.as_str(),
        ),
        (labels::ERROR_TYPE, "SUBREQUEST_HTTP_ERROR"),
    ];

    assert_histogram_count(
        &metrics,
        names::HTTP_CLIENT_REQUEST_DURATION,
        &attrs_request_failure,
        1,
    );

    let attrs = metrics.latest_attribute_names(names::HTTP_CLIENT_REQUEST_DURATION);
    assert!(
        attrs.contains(labels::GRAPHQL_RESPONSE_STATUS),
        "Expected {} attribute to be present",
        labels::GRAPHQL_RESPONSE_STATUS
    );
    assert!(
        attrs.contains(labels::ERROR_TYPE),
        "Expected {} attribute to be present",
        labels::ERROR_TYPE
    );
    // Transport failures happen before receiving a valid HTTP response from the subgraph,
    // so status code must not be present on these series.
    assert!(
        !attrs.contains(labels::HTTP_RESPONSE_STATUS_CODE),
        "Expected {} to be absent on transport failure",
        labels::HTTP_RESPONSE_STATUS_CODE
    );
}

/// Body checks run after the subgraph HTTP hooks, and both still land on the
/// client request metrics with their error code.
#[ntex::test]
async fn test_otlp_http_client_empty_body_and_bad_content_type_set_error_type() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let mut server = mockito::Server::new_async().await;
    let host = server.host_with_port();
    let _accounts = server
        .mock("POST", "/accounts")
        .with_status(200)
        .create_async()
        .await;
    let _products = server
        .mock("POST", "/products")
        .with_status(200)
        .with_header("content-type", "text/html")
        .with_body("<html></html>")
        .create_async()
        .await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          override_subgraph_urls:
            subgraphs:
              accounts:
                url: "http://{host}/accounts"
              products:
                url: "http://{host}/products"

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
                  temporality: cumulative
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .build()
        .start()
        .await;

    router
        .send_graphql_request("{ users { id } topProducts { upc } }", None, None)
        .await;

    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;

    for error_type in [
        "SUBGRAPH_RESPONSE_BODY_EMPTY",
        "SUBREQUEST_MALFORMED_RESPONSE",
    ] {
        let attrs = [
            (
                labels::GRAPHQL_RESPONSE_STATUS,
                values::GraphQLResponseStatus::Error.as_str(),
            ),
            (labels::ERROR_TYPE, error_type),
        ];
        assert_histogram_count(&metrics, names::HTTP_CLIENT_REQUEST_DURATION, &attrs, 1);
    }
}

/// Ensures `http.route` stays low-cardinality when it comes to the HTTP path, also when pattern matching is used.
#[ntex::test]
async fn test_otlp_http_route_metric_is_low_cardinality_for_persisted_document_paths() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let manifest = NamedTempFile::new().expect("failed to create temp persisted manifest");
    std::fs::write(
        manifest.path(),
        sonic_rs::to_string(&sonic_rs::json!({
            "doc-a": "{ topProducts { name } }",
            "doc-b": "{ topProducts { name } }",
            "doc-c": "{ topProducts { name } }",
        }))
        .expect("failed to serialize manifest"),
    )
    .expect("failed to write manifest");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          persisted_documents:
            enabled: true
            require_id: true
            storage:
              type: file
              path: "{}"
            selectors:
              - type: url_path_param
                template: /docs/:id

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
      "#,
            supergraph_path.to_str().unwrap(),
            manifest.path().display(),
            otlp_endpoint
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    // Each of these hits a distinct concrete request path (`/graphql/docs/doc-a`, etc.),
    // but all match the same registered `/graphql` endpoint.
    for doc_id in ["doc-a", "doc-b", "doc-c"] {
        let response = router
            .send_post_request(
                &format!("/graphql/docs/{doc_id}"),
                sonic_rs::json!({}),
                None,
            )
            .await;
        assert!(
            response.status().is_success(),
            "expected persisted document request to resolve successfully"
        );
    }

    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;

    // All 3 requests must have collapsed into the single, low-cardinality route template.
    let (count, _sum) = metrics.latest_histogram_count_sum(
        names::HTTP_SERVER_REQUEST_DURATION,
        &[(labels::HTTP_ROUTE, "/graphql")],
    );
    assert_eq!(
        count, 3,
        "expected all 3 requests to share a single http.route=/graphql series"
    );

    // None of the concrete per-document paths must have leaked into `http.route`.
    for doc_id in ["doc-a", "doc-b", "doc-c"] {
        let concrete_path = format!("/graphql/docs/{doc_id}");
        assert!(
            !metrics.has_histogram(
                names::HTTP_SERVER_REQUEST_DURATION,
                &[(labels::HTTP_ROUTE, concrete_path.as_str())],
            ),
            "did not expect a dedicated http.route series for concrete path {concrete_path}"
        );
    }
}

/// Ensures `http.route` stays low-cardinality when it comes to the HTTP path: requests that resolve to different
/// persisted-document paths under the same registered endpoint must all be reported
/// under a single `http.route` series, not one series per concrete path.
#[ntex::test]
async fn test_otlp_http_route_metric_is_low_cardinality_for_custom_graphql_paths() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          http:
            graphql_endpoint: /{{tenant}}/graphql

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    router
        .send_post_request(
            "/one/graphql",
            json!({
              "query": "{ users { id }",
            }),
            None,
        )
        .await;

    router
        .send_post_request(
            "/two/graphql",
            json!({
              "query": "{ users { id }",
            }),
            None,
        )
        .await;
    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;

    // All 3 requests must have collapsed into the single, low-cardinality route template.
    let (count, _sum) = metrics.latest_histogram_count_sum(
        names::HTTP_SERVER_REQUEST_DURATION,
        &[(labels::HTTP_ROUTE, "/{tenant}/graphql")],
    );
    assert_eq!(
        count, 2,
        "expected all 2 requests to share a single http.route=/{{tenant}}/graphql series"
    );
}

/// Ensures counters scraped via the Prometheus exporter have exactly one `_total`
/// suffix
#[ntex::test]
async fn issue_1389_test_prometheus_counter_names_have_single_total_suffix() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          telemetry:
            metrics:
              exporters:
                - kind: prometheus
      "#,
            supergraph_path.to_str().unwrap(),
        ))
        .build()
        .start()
        .await;

    router
        .send_graphql_request("{ users { id }", None, None)
        .await;

    let resp = router
        .serv()
        .get("/metrics")
        .send()
        .await
        .expect("failed to scrape /metrics");
    let body = resp.string_body().await;

    assert!(
        body.contains("hive_router_graphql_errors_total{"),
        "Expected a single `_total` suffix on the exported counter, got:\n{body}"
    );
    assert!(
        !body.contains("_total_total"),
        "Prometheus counter names must not double the `_total` suffix, got:\n{body}"
    );
}

/// Ensures the OTLP metrics exporter ships counter instrument names as-is, without any suffix modifications
#[ntex::test]
async fn issue_1389_test_otlp_counter_names_have_single_total_suffix() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .build()
        .start()
        .await;

    router
        .send_graphql_request("{ users { id }", None, None)
        .await;

    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;
    let attrs = [(labels::CODE, "GRAPHQL_PARSE_FAILED")];

    assert!(
        metrics.has_counter(names::GRAPHQL_ERRORS_TOTAL, &attrs),
        "Expected the OTLP instrument name to keep its single `_total` suffix ({})",
        names::GRAPHQL_ERRORS_TOTAL
    );

    let doubled_name = format!("{}_total", names::GRAPHQL_ERRORS_TOTAL);
    assert!(
        !metrics.has_counter(&doubled_name, &attrs),
        "OTLP counter names must not double the `_total` suffix, but found {doubled_name}"
    );
}

/// Ensures `request_dedupe.joined_total` increments once per inbound request that joined
/// an already in-flight deduplicated request, instead of executing its own.
#[ntex::test]
async fn test_otlp_request_dedupe_joined_total_counter_increments_when_requests_join_inflight() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let subgraphs = TestSubgraphs::builder()
        .with_delay(Duration::from_millis(100))
        .build()
        .start()
        .await;

    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          traffic_shaping:
            all:
              dedupe_enabled: false
            router:
              dedupe:
                enabled: true

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .build()
        .start()
        .await;

    let request_count = 12;
    let mut requests = FuturesUnordered::new();

    for _ in 0..request_count {
        requests.push(router.send_graphql_request(
            r#"
            {
                topProducts {
                    name
                    price
                }
            }
            "#,
            None,
            None,
        ));
    }

    while let Some(response) = requests.next().await {
        assert!(response.status().is_success(), "Expected 200 OK");
    }

    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;
    let query_attrs = [(labels::GRAPHQL_OPERATION_TYPE, "query")];

    assert!(
        metrics.has_counter(names::REQUEST_DEDUPE_JOINED_TOTAL, &query_attrs),
        "Expected {} with graphql.operation.type=query to be recorded when requests join an in-flight request",
        names::REQUEST_DEDUPE_JOINED_TOTAL
    );

    let joined_total = metrics.latest_counter(names::REQUEST_DEDUPE_JOINED_TOTAL, &query_attrs);
    assert!(
        joined_total > 0.0 && joined_total < request_count as f64,
        "expected between 1 and {} joined requests, got {joined_total}",
        request_count - 1
    );
}

/// Ensures `request_dedupe.joined_total` is never recorded when inbound dedupe is disabled,
/// even when identical requests are sent concurrently.
#[ntex::test]
async fn test_otlp_request_dedupe_joined_total_absent_when_dedupe_disabled() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let subgraphs = TestSubgraphs::builder()
        .with_delay(Duration::from_millis(100))
        .build()
        .start()
        .await;

    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          traffic_shaping:
            all:
              dedupe_enabled: false

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .build()
        .start()
        .await;

    let request_count = 12;
    let mut requests = FuturesUnordered::new();

    for _ in 0..request_count {
        requests.push(router.send_graphql_request(
            r#"
            {
                topProducts {
                    name
                    price
                }
            }
            "#,
            None,
            None,
        ));
    }

    while let Some(response) = requests.next().await {
        assert!(response.status().is_success(), "Expected 200 OK");
    }

    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;
    let no_attrs: [(&str, &str); 0] = [];

    assert!(
        !metrics.has_counter(names::REQUEST_DEDUPE_JOINED_TOTAL, &no_attrs),
        "Expected {} to be absent when router-level dedupe is disabled",
        names::REQUEST_DEDUPE_JOINED_TOTAL
    );
}

/// Ensures a request that hits the router's `request_timeout` keeps its operation labels.
///
/// The operation's identity is learned while the pipeline runs, and the timeout drops the
/// pipeline, so the HTTP server metrics must still name the operation and its type.
#[ntex::test]
async fn test_otlp_http_server_metrics_keep_operation_labels_on_router_timeout() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    let subgraphs = TestSubgraphs::builder()
        .with_delay(Duration::from_secs(5))
        .build()
        .start()
        .await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          traffic_shaping:
            router:
              request_timeout: 500ms

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    let res = router
        .send_graphql_request("query UsersQuery { users { id } }", None, None)
        .await;
    assert_eq!(res.status(), ntex::http::StatusCode::GATEWAY_TIMEOUT);

    wait_for_metrics_export().await;

    let metrics = otlp_collector.metrics_view().await;
    let attrs = [
        (labels::HTTP_REQUEST_METHOD, "POST"),
        (labels::HTTP_ROUTE, "/graphql"),
        (labels::HTTP_RESPONSE_STATUS_CODE, "504"),
        (labels::GRAPHQL_OPERATION_NAME, "UsersQuery"),
        (labels::GRAPHQL_OPERATION_TYPE, "query"),
        (
            labels::GRAPHQL_RESPONSE_STATUS,
            values::GraphQLResponseStatus::Error.as_str(),
        ),
    ];

    assert_histogram_count(&metrics, names::HTTP_SERVER_REQUEST_DURATION, &attrs, 1);
}

/// A deferred response is recorded once its last part is out: its duration covers the slow
/// deferred call, and an error that only a deferred part has makes it an error.
#[ntex::test]
async fn test_otlp_http_metrics_wait_for_the_last_deferred_part() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");

    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();

    // the deferred `inStock` comes from a slow inventory that fails
    let subgraphs = TestSubgraphs::builder()
        .with_on_request(|req| {
            (req.path == "/inventory").then(|| {
                crate::testkit::ResponseLike::new(
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    Some("boom".to_string()),
                    None,
                )
            })
        })
        .with_path_delay("/inventory", Duration::from_millis(400))
        .build()
        .start()
        .await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
          supergraph:
            source: file
            path: {}

          defer:
            enabled: true

          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    let response = router
        .send_graphql_request(
            "{ topProducts(first: 1) { upc ... @defer { inStock } } }",
            None,
            crate::some_header_map! { http::header::ACCEPT => "multipart/mixed" },
        )
        .await;
    assert_eq!(response.status(), 200);
    // the primary part has no errors, only the deferred one does
    let body = response.string_body().await;
    assert!(body.contains(r#""hasNext":true"#), "{body}");
    assert!(body.contains("inventory"), "{body}");

    wait_for_metrics_export().await;
    let metrics = otlp_collector.metrics_view().await;

    let status = |status: values::GraphQLResponseStatus| {
        [
            (labels::HTTP_ROUTE, "/graphql"),
            (labels::GRAPHQL_RESPONSE_STATUS, status.as_str()),
        ]
    };
    let (count, duration) = metrics.latest_histogram_count_sum(
        names::HTTP_SERVER_REQUEST_DURATION,
        &status(values::GraphQLResponseStatus::Error),
    );
    assert_eq!(
        count, 1,
        "the deferred part's error should make it an error"
    );
    assert!(
        duration >= 0.4,
        "the duration should cover the slow deferred call, got {duration}s"
    );
    assert!(
        !metrics.has_histogram(
            names::HTTP_SERVER_REQUEST_DURATION,
            &status(values::GraphQLResponseStatus::Ok),
        ),
        "recorded as ok with the response head"
    );
    let (count, size) = metrics.latest_histogram_count_sum(
        names::HTTP_SERVER_RESPONSE_BODY_SIZE,
        &status(values::GraphQLResponseStatus::Error),
    );
    assert_eq!(count, 1);
    assert_eq!(
        size,
        body.len() as f64,
        "the body size should count every part"
    );
    // the deferred part's error is counted by its code
    assert!(
        metrics.has_counter(
            names::GRAPHQL_ERRORS_TOTAL,
            &[(labels::CODE, "SUBREQUEST_MALFORMED_RESPONSE")]
        ),
        "the deferred part's error should be in the error metrics, body: {body}"
    );
}

/// Masking is for the client: the error metric counts a subgraph error by the code it came
/// with, also when masking takes the code out of the response
#[ntex::test]
async fn test_otlp_graphql_errors_total_counts_codes_before_masking() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();
    let subgraphs = TestSubgraphs::builder()
        .with_on_request(|req| {
            (req.path == "/inventory").then(|| {
                crate::testkit::ResponseLike::new(
                    axum::http::StatusCode::OK,
                    Some(
                        r#"{"data":{"_entities":[{"inStock":null}]},"errors":[{"message":"down","path":["_entities",0,"inStock"],"extensions":{"code":"INVENTORY_DOWN"}}]}"#
                            .to_string(),
                    ),
                    crate::some_header_map! { http::header::CONTENT_TYPE => "application/json" },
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
            path: {}
          error_masking:
            all:
              extensions:
                mode: deny
                keys: [code]
          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    let body = router
        .send_graphql_request("{ topProducts(first: 1) { upc inStock } }", None, None)
        .await
        .string_body()
        .await;
    assert!(body.contains("inStock"), "{body}");
    assert!(!body.contains("INVENTORY_DOWN"), "{body}");

    wait_for_metrics_export().await;
    let metrics = otlp_collector.metrics_view().await;
    assert_counter_eq(
        &metrics,
        names::GRAPHQL_ERRORS_TOTAL,
        &[(labels::CODE, "INVENTORY_DOWN")],
        1.0,
    );
}

/// A null the router finds in a non-null place is an error of the response: the error metric
/// counts it like the subgraphs' ones
#[ntex::test]
async fn test_otlp_graphql_errors_total_counts_non_null_violations() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let otlp_endpoint = otlp_collector.http_metrics_endpoint();
    let subgraphs = TestSubgraphs::builder()
        .with_on_request(|req| {
            (req.path == "/products").then(|| {
                crate::testkit::ResponseLike::new(
                    axum::http::StatusCode::OK,
                    Some(r#"{"data":{"topProducts":[{"upc":null}]}}"#.to_string()),
                    crate::some_header_map! { http::header::CONTENT_TYPE => "application/json" },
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
            path: {}
          telemetry:
            metrics:
              exporters:
                - kind: otlp
                  endpoint: {}
                  protocol: http
                  interval: 30ms
                  max_export_timeout: 2s
      "#,
            supergraph_path.to_str().unwrap(),
            otlp_endpoint
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    let body = router
        .send_graphql_request("{ topProducts(first: 1) { upc } }", None, None)
        .await
        .string_body()
        .await;
    assert!(body.contains("NON_NULL_VIOLATION"), "{body}");

    wait_for_metrics_export().await;
    let metrics = otlp_collector.metrics_view().await;
    assert_counter_eq(
        &metrics,
        names::GRAPHQL_ERRORS_TOTAL,
        &[(labels::CODE, "NON_NULL_VIOLATION")],
        1.0,
    );
}
