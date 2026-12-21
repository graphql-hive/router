use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;

use crate::testkit::{TestRouter, TestSubgraphs};

/// A simple mock HTTP server that captures usage report requests.
pub(crate) struct MockUsageEndpoint {
    pub(crate) address: String,
    reports: Arc<Mutex<Vec<serde_json::Value>>>,
    _handle: std::thread::JoinHandle<()>,
}

impl MockUsageEndpoint {
    pub(crate) fn start() -> Self {
        let server =
            tiny_http::Server::http("127.0.0.1:0").expect("Failed to start mock usage endpoint");
        let address = format!("http://{}", server.server_addr());
        let reports: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let reports_clone = reports.clone();

        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("Failed to create tokio runtime for mock usage endpoint");

            for mut request in server.incoming_requests() {
                let mut body = Vec::new();
                let mut reader = request.as_reader();
                let _ = std::io::Read::read_to_end(&mut reader, &mut body);

                if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&body) {
                    rt.block_on(async {
                        reports_clone.lock().await.push(json);
                    });
                }

                let response = tiny_http::Response::from_string("{}");
                let _ = request.respond(response);
            }
        });

        MockUsageEndpoint {
            address,
            reports,
            _handle: handle,
        }
    }

    /// Wait until at least `count` reports have been received, with a timeout.
    pub(crate) async fn wait_for_reports(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if self.reports.lock().await.len() >= count {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "Timed out waiting for {} usage reports, got {}",
                count,
                self.reports.try_lock().map(|r| r.len()).unwrap_or(0)
            )
        });
    }

    /// Wait for a short duration and assert no reports arrived.
    async fn assert_no_reports(&self, wait: Duration) {
        tokio::time::sleep(wait).await;
        let reports = self.reports.lock().await;
        assert!(
            reports.is_empty(),
            "Expected no usage reports but got {}",
            reports.len()
        );
    }

    pub(crate) async fn reports(&self) -> Vec<serde_json::Value> {
        self.reports.lock().await.clone()
    }

    /// Returns the total number of operations across all received reports.
    async fn total_operations_count(&self) -> usize {
        let reports = self.reports.lock().await;
        reports
            .iter()
            .filter_map(|r| r.get("operations"))
            .filter_map(|ops| ops.as_array())
            .map(|ops| ops.len())
            .sum()
    }
}

/// Test that reports are sent when no exclude expression is configured.
#[ntex::test]
async fn usage_reporting_sends_reports_without_exclude() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let mock = MockUsageEndpoint::start();
    let usage_endpoint = &mock.address;

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: {supergraph_path}

            telemetry:
              hive:
                token: test-token
                usage_reporting:
                  enabled: true
                  endpoint: {usage_endpoint}
                  buffer_size: 1
                  flush_interval: 100ms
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

    // The buffer_size=1 means flush happens immediately after the first report
    mock.wait_for_reports(1).await;

    let reports = mock.reports().await;
    assert!(!reports.is_empty(), "Expected at least one report");
    let first_report = &reports[0];
    assert!(
        first_report.get("operations").is_some(),
        "Report should contain operations"
    );
}

/// Test that an exclude expression matching the operation name prevents the report from being sent.
#[ntex::test]
async fn usage_reporting_excludes_by_operation_name() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let mock = MockUsageEndpoint::start();
    let usage_endpoint = &mock.address;

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: {supergraph_path}

            telemetry:
              hive:
                token: test-token
                usage_reporting:
                  enabled: true
                  endpoint: {usage_endpoint}
                  buffer_size: 1
                  flush_interval: 100ms
                  exclude:
                    expression: '.request.operation.name == "ExcludedOp"'
            "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    // Send a request with the excluded operation name
    let res = router
        .send_graphql_request("query ExcludedOp { users { id } }", None, None)
        .await;
    assert!(res.status().is_success());

    // Wait a reasonable time to ensure no reports arrive
    mock.assert_no_reports(Duration::from_secs(2)).await;
}

/// Test that an exclude expression does NOT exclude non-matching operations.
#[ntex::test]
async fn usage_reporting_does_not_exclude_non_matching_operations() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let mock = MockUsageEndpoint::start();
    let usage_endpoint = &mock.address;

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: {supergraph_path}

            telemetry:
              hive:
                token: test-token
                usage_reporting:
                  enabled: true
                  endpoint: {usage_endpoint}
                  buffer_size: 1
                  flush_interval: 100ms
                  exclude:
                    expression: '.request.operation.name == "ExcludedOp"'
            "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    // Send a request with a different operation name (should NOT be excluded)
    let res = router
        .send_graphql_request("query AllowedOp { users { id } }", None, None)
        .await;
    assert!(res.status().is_success());

    mock.wait_for_reports(1).await;

    let reports = mock.reports().await;
    assert!(
        !reports.is_empty(),
        "Expected report for non-excluded operation"
    );
}

/// Test that an exclude expression can filter by request header.
#[ntex::test]
async fn usage_reporting_excludes_by_header() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let mock = MockUsageEndpoint::start();
    let usage_endpoint = &mock.address;

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: {supergraph_path}

            telemetry:
              hive:
                token: test-token
                usage_reporting:
                  enabled: true
                  endpoint: {usage_endpoint}
                  buffer_size: 1
                  flush_interval: 100ms
                  exclude:
                    expression: '.request.headers."x-internal" == "true"'
            "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    // Send with the x-internal header - should be excluded
    let res = router
        .send_graphql_request(
            "{ users { id } }",
            None,
            Some({
                let mut headers = http::HeaderMap::new();
                headers.insert("x-internal", "true".parse().unwrap());
                headers
            }),
        )
        .await;
    assert!(res.status().is_success());

    mock.assert_no_reports(Duration::from_secs(2)).await;
}

/// Test that requests without the excluded header still get reported.
#[ntex::test]
async fn usage_reporting_sends_when_header_not_matching() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let mock = MockUsageEndpoint::start();
    let usage_endpoint = &mock.address;

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: {supergraph_path}

            telemetry:
              hive:
                token: test-token
                usage_reporting:
                  enabled: true
                  endpoint: {usage_endpoint}
                  buffer_size: 1
                  flush_interval: 100ms
                  exclude:
                    expression: '.request.headers."x-internal" == "true"'
            "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    // Send without the x-internal header - should NOT be excluded
    let res = router
        .send_graphql_request("{ users { id } }", None, None)
        .await;
    assert!(res.status().is_success());

    mock.wait_for_reports(1).await;

    let reports = mock.reports().await;
    assert!(
        !reports.is_empty(),
        "Expected report when header does not match"
    );
}

/// Test a complex exclude expression using if/else to exclude introspection AND mutations.
#[ntex::test]
async fn usage_reporting_complex_exclude_expression() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let mock_excluded = MockUsageEndpoint::start();
    let usage_endpoint = &mock_excluded.address;

    let subgraphs = TestSubgraphs::builder().build().start().await;

    // Exclude IntrospectionQuery by name OR any request with x-exclude header
    let exclude_expr = r#"if (.request.operation.name == "IntrospectionQuery") { true } else if (.request.headers."x-exclude" == "yes") { true } else { false }"#;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: {supergraph_path}

            telemetry:
              hive:
                token: test-token
                usage_reporting:
                  enabled: true
                  endpoint: {usage_endpoint}
                  buffer_size: 1
                  flush_interval: 100ms
                  exclude:
                    expression: '{exclude_expr}'
            "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    // 1st request: IntrospectionQuery - should be excluded
    let res = router
        .send_graphql_request("query IntrospectionQuery { __typename }", None, None)
        .await;
    assert!(res.status().is_success());

    // 2nd request: with x-exclude header - should be excluded
    let res = router
        .send_graphql_request(
            "query SomeOp { users { id } }",
            None,
            Some({
                let mut headers = http::HeaderMap::new();
                headers.insert("x-exclude", "yes".parse().unwrap());
                headers
            }),
        )
        .await;
    assert!(res.status().is_success());

    // Neither should have generated a report
    mock_excluded
        .assert_no_reports(Duration::from_secs(2))
        .await;

    // 3rd request: normal query - should be reported
    let res = router
        .send_graphql_request("query NormalQuery { users { id } }", None, None)
        .await;
    assert!(res.status().is_success());

    mock_excluded.wait_for_reports(1).await;

    let total_ops = mock_excluded.total_operations_count().await;
    assert!(
        total_ops >= 1,
        "Expected at least one operation in reports for non-excluded query"
    );
}

/// Test backward compatibility with legacy operation-name list in usage_reporting.exclude.
#[ntex::test]
async fn usage_reporting_legacy_exclude_list_still_excludes() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let mock = MockUsageEndpoint::start();
    let usage_endpoint = &mock.address;

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
                        supergraph:
                            source: file
                            path: {supergraph_path}

                        telemetry:
                            hive:
                                token: test-token
                                usage_reporting:
                                    enabled: true
                                    endpoint: {usage_endpoint}
                                    buffer_size: 1
                                    flush_interval: 100ms
                                    exclude:
                                        - ExcludedOp
                        "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    let res = router
        .send_graphql_request("query ExcludedOp { users { id } }", None, None)
        .await;
    assert!(res.status().is_success());

    mock.assert_no_reports(Duration::from_secs(2)).await;
}

/// Test backward compatibility with legacy list while allowing non-matching operations.
#[ntex::test]
async fn usage_reporting_legacy_exclude_list_allows_non_matching_operation() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let mock = MockUsageEndpoint::start();
    let usage_endpoint = &mock.address;

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
                        supergraph:
                            source: file
                            path: {supergraph_path}

                        telemetry:
                            hive:
                                token: test-token
                                usage_reporting:
                                    enabled: true
                                    endpoint: {usage_endpoint}
                                    buffer_size: 1
                                    flush_interval: 100ms
                                    exclude:
                                        - ExcludedOp
                        "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    let res = router
        .send_graphql_request("query AllowedOp { users { id } }", None, None)
        .await;
    assert!(res.status().is_success());

    mock.wait_for_reports(1).await;
}

/// Test explicit expression object format for usage_reporting.exclude.
#[ntex::test]
async fn usage_reporting_exclude_expression_object_excludes() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let mock = MockUsageEndpoint::start();
    let usage_endpoint = &mock.address;

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
                        supergraph:
                            source: file
                            path: {supergraph_path}

                        telemetry:
                            hive:
                                token: test-token
                                usage_reporting:
                                    enabled: true
                                    endpoint: {usage_endpoint}
                                    buffer_size: 1
                                    flush_interval: 100ms
                                    exclude:
                                        expression: '.request.operation.name == "ExcludedOp"'
                        "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    let res = router
        .send_graphql_request("query ExcludedOp { users { id } }", None, None)
        .await;
    assert!(res.status().is_success());

    mock.assert_no_reports(Duration::from_secs(2)).await;

    drop(router);
}

#[ntex::test]
async fn usage_reporting_at_least_once_keeps_first_occurrence_at_zero_rate() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let mock = MockUsageEndpoint::start();
    let usage_endpoint = &mock.address;

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: {supergraph_path}

            telemetry:
              hive:
                token: test-token
                usage_reporting:
                  enabled: true
                  endpoint: {usage_endpoint}
                  sampling:
                    rate: "0%"
                    at_least_once:
                      key: operation_name
                  buffer_size: 1
                  flush_interval: 100ms
            "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    let res = router
        .send_graphql_request("query GetUsers { users { id } }", None, None)
        .await;
    assert!(res.status().is_success());

    let res = router
        .send_graphql_request("query GetUsers { users { id } }", None, None)
        .await;
    assert!(res.status().is_success());

    mock.wait_for_reports(1).await;
    let total_ops = mock.total_operations_count().await;
    assert_eq!(
        total_ops, 1,
        "expected only the first occurrence to be reported"
    );
}

#[ntex::test]
async fn at_least_once_operation_name_different_body() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let mock = MockUsageEndpoint::start();
    let usage_endpoint = &mock.address;

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: {supergraph_path}

            telemetry:
              hive:
                token: test-token
                usage_reporting:
                  enabled: true
                  endpoint: {usage_endpoint}
                  sampling:
                    rate: "0%"
                    at_least_once:
                      key: operation_name
                  buffer_size: 1
                  flush_interval: 100ms
            "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    assert!(router
        .send_graphql_request("query foo { users { id } }", None, None)
        .await
        .status()
        .is_success());
    assert!(router
        .send_graphql_request("query foo { users { username } }", None, None)
        .await
        .status()
        .is_success());

    mock.wait_for_reports(1).await;
    let total_ops = mock.total_operations_count().await;
    // We expect only one operation, as we group by operation name,
    // even though the body is different..
    assert_eq!(total_ops, 1);
}

#[ntex::test]
async fn at_least_once_operation_body() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let mock = MockUsageEndpoint::start();
    let usage_endpoint = &mock.address;

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: {supergraph_path}

            telemetry:
              hive:
                token: test-token
                usage_reporting:
                  enabled: true
                  endpoint: {usage_endpoint}
                  sampling:
                    rate: "0%"
                    at_least_once:
                      key: operation_body
                  buffer_size: 1
                  flush_interval: 100ms
            "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    let op1 = "{ users { id } }";
    let op2 = "{ users { username } }";

    assert!(router
        .send_graphql_request(op1, None, None)
        .await
        .status()
        .is_success());
    assert!(router
        .send_graphql_request(op2, None, None)
        .await
        .status()
        .is_success());

    mock.wait_for_reports(1).await;
    let total_ops = mock.total_operations_count().await;
    assert_eq!(total_ops, 2);

    // Repeat the requests and send one more
    assert!(router
        .send_graphql_request(op1, None, None)
        .await
        .status()
        .is_success());
    assert!(router
        .send_graphql_request(op2, None, None)
        .await
        .status()
        .is_success());
    assert!(router
        .send_graphql_request("{ users { id username } }", None, None)
        .await
        .status()
        .is_success());

    mock.wait_for_reports(2).await;
    let total_ops = mock.total_operations_count().await;
    // We expect to get only the new operation
    assert_eq!(total_ops, 3);
}

#[ntex::test]
async fn at_least_once_many_key_type_and_name() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let mock = MockUsageEndpoint::start();
    let usage_endpoint = &mock.address;

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: {supergraph_path}

            telemetry:
              hive:
                token: test-token
                usage_reporting:
                  enabled: true
                  endpoint: {usage_endpoint}
                  sampling:
                    rate: "0%"
                    at_least_once:
                      key:
                        - operation_name
                        - operation_type
                  buffer_size: 1
                  flush_interval: 100ms
            "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    assert!(router
        .send_graphql_request("query SharedName { users { id } }", None, None)
        .await
        .status()
        .is_success());
    assert!(router
        .send_graphql_request("query SharedName { users { name } }", None, None)
        .await
        .status()
        .is_success());
    assert!(router
        .send_graphql_request("mutation SharedName { upload }", None, None)
        .await
        .status()
        .is_success());

    mock.wait_for_reports(1).await;
    let total_ops = mock.total_operations_count().await;
    // We expect query+SharedName (deduplicated) and mutation+SharedName only.
    assert_eq!(total_ops, 2);
}

#[ntex::test]
async fn usage_reporting_exclude_runs_before_at_least_once() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let mock = MockUsageEndpoint::start();
    let usage_endpoint = &mock.address;

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: {supergraph_path}

            telemetry:
              hive:
                token: test-token
                usage_reporting:
                  enabled: true
                  endpoint: {usage_endpoint}
                  exclude:
                    expression: '.request.headers."x-skip" == "true"'
                  sampling:
                    rate: "0%"
                    at_least_once:
                      key:
                        - operation_name
                  buffer_size: 1
                  flush_interval: 100ms
            "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    let op = "query GetUsers { users { id } }";

    // Excluded
    assert!(router
        .send_graphql_request(
            op,
            None,
            Some({
                let mut headers = http::HeaderMap::new();
                headers.insert("x-skip", "true".parse().unwrap());
                headers
            }),
        )
        .await
        .status()
        .is_success());
    // Included
    assert!(router
        .send_graphql_request("query FetchUsers { users { id name } }", None, None,)
        .await
        .status()
        .is_success());

    mock.wait_for_reports(1).await;
    let total_ops = mock.total_operations_count().await;
    assert_eq!(total_ops, 1);

    assert!(router
        .send_graphql_request(op, None, None)
        .await
        .status()
        .is_success());
    assert!(router
        .send_graphql_request(op, None, None)
        .await
        .status()
        .is_success());

    mock.wait_for_reports(2).await;
    let total_ops = mock.total_operations_count().await;
    assert_eq!(total_ops, 2);
}

/// Test that an operation resolved from a persisted document reports the resolved
/// document id as `persistedDocumentHash`, while a plain query reports none.
/// https://github.com/graphql-hive/router/issues/1343
#[ntex::test]
async fn usage_reporting_includes_persisted_document_hash() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let mock = MockUsageEndpoint::start();
    let usage_endpoint = &mock.address;

    let doc_id = "app~1.0.0~sha256:usage123";
    let manifest = tempfile::NamedTempFile::new().expect("failed to create manifest file");
    std::fs::write(
        manifest.path(),
        sonic_rs::to_string(&sonic_rs::json!({ doc_id: "{ users { id } }" }))
            .expect("failed to serialize manifest"),
    )
    .expect("failed to write manifest");

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: {supergraph_path}

            persisted_documents:
              enabled: true
              storage:
                type: file
                path: "{manifest_path}"

            telemetry:
              hive:
                token: test-token
                usage_reporting:
                  enabled: true
                  endpoint: {usage_endpoint}
                  buffer_size: 1
                  flush_interval: 100ms
            "#,
            manifest_path = manifest.path().display(),
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    // Resolved from the persisted document manifest.
    let res = router
        .send_post_request("/graphql", sonic_rs::json!({ "documentId": doc_id }), None)
        .await;
    assert!(res.status().is_success());

    mock.wait_for_reports(1).await;
    let reports = mock.reports().await;
    let operations = reports[0]["operations"]
        .as_array()
        .expect("report should contain operations");
    assert_eq!(operations.len(), 1);
    assert_eq!(
        operations[0]["persistedDocumentHash"].as_str(),
        Some(doc_id),
        "operation should carry the resolved persisted document id: {}",
        reports[0]
    );

    // A plain query (allowed since require_id is off) must not carry a hash.
    let res = router
        .send_graphql_request("{ users { id } }", None, None)
        .await;
    assert!(res.status().is_success());

    mock.wait_for_reports(2).await;
    let reports = mock.reports().await;
    let operations = reports[1]["operations"]
        .as_array()
        .expect("report should contain operations");
    assert_eq!(operations.len(), 1);
    assert!(
        operations[0]["persistedDocumentHash"].is_null(),
        "plain query must not report a persisted document hash: {}",
        reports[1]
    );
}

/// A WebSocket subscribe message that names a persisted document in its `extensions` reports
/// the resolved document id too, same as over HTTP.
#[ntex::test]
async fn usage_reporting_includes_persisted_document_hash_over_websocket() {
    use futures::StreamExt;
    use hive_router::config::traffic_shaping::DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT;
    use hive_router::executor::executors::{
        graphql_transport_ws::SubscribePayload, websocket_client::WsClient,
    };

    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let mock = MockUsageEndpoint::start();
    let usage_endpoint = &mock.address;

    let doc_id = "app~1.0.0~sha256:usagews";
    let manifest = tempfile::NamedTempFile::new().expect("failed to create manifest file");
    std::fs::write(
        manifest.path(),
        sonic_rs::to_string(&sonic_rs::json!({ doc_id: "{ users { id } }" }))
            .expect("failed to serialize manifest"),
    )
    .expect("failed to write manifest");

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: {supergraph_path}

            websocket:
              enabled: true

            persisted_documents:
              enabled: true
              storage:
                type: file
                path: "{manifest_path}"

            telemetry:
              hive:
                token: test-token
                usage_reporting:
                  enabled: true
                  endpoint: {usage_endpoint}
                  buffer_size: 1
                  flush_interval: 100ms
            "#,
            manifest_path = manifest.path().display(),
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    let mut ws_client = WsClient::new(router.ws().await)
        .init(None, DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT)
        .await
        .expect("failed to init the WebSocket client");
    let extensions = [(
        "persistedQuery".to_string(),
        sonic_rs::json!({ "sha256Hash": doc_id }),
    )]
    .into_iter()
    .collect();
    let payload = SubscribePayload {
        extensions: Some(extensions),
        ..Default::default()
    };
    let responses: Vec<_> = ws_client
        .subscribe(payload, None)
        .await
        .expect("failed to subscribe")
        .collect()
        .await;
    assert_eq!(responses.len(), 1);
    let response = responses[0].as_ref().expect("the operation should succeed");
    assert!(response.errors.is_none(), "unexpected errors");

    mock.wait_for_reports(1).await;
    let reports = mock.reports().await;
    let operations = reports[0]["operations"]
        .as_array()
        .expect("report should contain operations");
    assert_eq!(operations.len(), 1);
    assert_eq!(
        operations[0]["persistedDocumentHash"].as_str(),
        Some(doc_id),
        "operation should carry the resolved persisted document id: {}",
        reports[0]
    );
}

/// With `process_variables` enabled, input-object variables are reported from the runtime
/// payload: only the fields present in a request appear, and executions of the same operation
/// with different variables all contribute to its coordinates.
#[ntex::test]
async fn usage_reporting_process_variables_reports_only_provided_input_fields() {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let mock = MockUsageEndpoint::start();
    let usage_endpoint = &mock.address;

    let subgraphs = TestSubgraphs::builder().build().start().await;

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: {supergraph_path}

            telemetry:
              hive:
                token: test-token
                usage_reporting:
                  enabled: true
                  endpoint: {usage_endpoint}
                  buffer_size: 1
                  flush_interval: 100ms
                  process_variables: true
            "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    let operation = r#"
        mutation OneOf($input: OneOfTestInput!) {
            oneofTest(input: $input) { string }
        }
    "#;
    for variables in [
        sonic_rs::json!({ "input": { "string": "a" } }),
        sonic_rs::json!({ "input": { "int": 1 } }),
    ] {
        let res = router
            .send_graphql_request(operation, Some(variables), None)
            .await;
        assert!(res.status().is_success());
    }

    tokio::time::timeout(Duration::from_secs(10), async {
        while mock.total_operations_count().await < 2 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("Timed out waiting for both operations to be reported");

    // buffer_size=1 flushes each execution on its own, so union the operation record fields
    // across every received report
    let fields: HashSet<String> = mock
        .reports()
        .await
        .iter()
        .filter_map(|report| report.get("map")?.as_object())
        .flat_map(|map| map.values())
        .filter_map(|record| record.get("fields")?.as_array())
        .flatten()
        .filter_map(|field| field.as_str().map(str::to_string))
        .collect();

    for expected in [
        "Mutation.oneofTest",
        "Mutation.oneofTest.input",
        "Mutation.oneofTest.input!",
        "OneOfTestInput.string",
        "OneOfTestInput.string!",
        "OneOfTestInput.int",
        "OneOfTestInput.int!",
        "OneOfTestResult.string",
        "String",
        "Int",
    ] {
        assert!(
            fields.contains(expected),
            "missing {expected} in {fields:?}"
        );
    }
    for unexpected in [
        "OneOfTestInput.float",
        "OneOfTestInput.boolean",
        "OneOfTestInput.id",
        "Float",
        "Boolean",
        "ID",
    ] {
        assert!(
            !fields.contains(unexpected),
            "unexpected {unexpected} in {fields:?}"
        );
    }
}

/// An error in a deferred part counts: the report goes out after the last part.
#[ntex::test]
async fn usage_reporting_counts_errors_of_deferred_parts() {
    use crate::testkit::{ClientResponseExt, RequestLike, ResponseLike};

    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    let supergraph_path = supergraph_path.to_str().unwrap();

    let mock = MockUsageEndpoint::start();
    let usage_endpoint = &mock.address;

    // only the deferred part calls reviews, and it fails
    let subgraphs = TestSubgraphs::builder()
        .with_on_request(|req: RequestLike| {
            (req.path == "/reviews").then(|| {
                let mut headers = http::HeaderMap::new();
                headers.insert(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/json"),
                );
                ResponseLike {
                    status: axum::http::StatusCode::OK,
                    headers,
                    body: Some(bytes::Bytes::from_static(
                        br#"{"data":{"_entities":[null]},"errors":[{"message":"reviews are down"}]}"#,
                    )),
                }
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

            defer:
              enabled: true

            telemetry:
              hive:
                token: test-token
                usage_reporting:
                  enabled: true
                  endpoint: {usage_endpoint}
                  buffer_size: 1
                  flush_interval: 100ms
            "#,
        ))
        .with_subgraphs(&subgraphs)
        .build()
        .start()
        .await;

    let res = router
        .send_graphql_request(
            "{ me { id ... @defer { reviews { id } } } }",
            None,
            crate::testkit::some_header_map!(http::header::ACCEPT => "multipart/mixed"),
        )
        .await;
    assert!(res.status().is_success());
    let body = res.string_body().await;
    assert!(body.contains("DOWNSTREAM_SERVICE_ERROR"), "{body}");

    mock.wait_for_reports(1).await;
    let reports = mock.reports().await;
    let execution = &reports[0]["operations"][0]["execution"];
    assert_eq!(execution["ok"], false, "{execution}");
    assert_eq!(execution["errorsTotal"], 1, "{execution}");
}
