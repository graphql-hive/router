use crate::{
    some_header_map,
    testkit::{
        otel::OtlpCollector,
        stdout::{CaptureStdoutExt, StdOutCaptureBridge},
        ClientResponseExt, Started, TestRouter, TestRouterBuilder, TestSubgraphs,
    },
};
use hive_router::config::traffic_shaping::DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT;
use hive_router::telemetry::logging::targets;
use hive_router::{
    async_trait, get_current_summary,
    plugins::hooks::on_execute::{
        OnExecuteEndHookPayload, OnExecuteStartHookPayload, OnExecuteStartHookResult,
    },
    plugins::hooks::on_http_request::{OnHttpRequestHookFuture, OnHttpRequestHookPayload},
    plugins::hooks::on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
    plugins::plugin_trait::{EndHookPayload, RouterPlugin, StartHookPayload},
    set_summary_attribute, set_summary_message, GraphQLError,
};
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use insta::assert_json_snapshot;
use serde_json::{Map, Value};
use sonic_rs::{json, JsonContainerTrait, JsonValueTrait};
use std::collections::BTreeMap;
use tracing::debug;

const TEST_QUERY: &str = "{ users { id } }";
const TRACEPARENT_VALUE: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
const TRACEPARENT_TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const LOG_LINES_BASELINE: usize = 1;

const LOG_HTTP_REQUEST_START: &str = "http request started";
const LOG_HTTP_REQUEST_COMPLETED: &str = "http request completed";
const LOG_GRAPHQL_REQUEST_START: &str = "graphql request started";
const LOG_GRAPHQL_REQUEST_COMPLETED: &str = "graphql request completed";
const LOG_SUBGRAPH_REQUEST_START: &str = "executing subgraph request";
const LOG_SUBGRAPH_REQUEST_COMPLETED: &str = "subgraph execution completed";

fn router_with_telemetry(telemetry_yaml: &str) -> TestRouterBuilder {
    let supergraph_path =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("supergraph.graphql");
    TestRouter::builder().inline_config(format!(
        "supergraph:\n  source: file\n  path: {}\n\n{}",
        supergraph_path.to_str().unwrap(),
        telemetry_yaml,
    ))
}

/// Builds a router with telemetry logging exporting to stdout in the given format ("text" or "json").
fn router_with_stdout_logging(format: &str, level: &str) -> TestRouterBuilder {
    router_with_telemetry(&format!(
        "\
log:
  level: {level}
  format: {format}
"
    ))
}

/// Starts subgraphs and a router wired together. The subgraphs must remain alive for the
/// duration of the test, so the caller should bind them to a `_subgraphs` variable.
async fn setup_router(builder: TestRouterBuilder) -> (TestSubgraphs<Started>, TestRouter<Started>) {
    let subgraphs = TestSubgraphs::builder().build().start().await;
    let router = builder.with_subgraphs(&subgraphs).build().start().await;
    (subgraphs, router)
}

fn single_header(name: &'static str, value: &'static str) -> HeaderMap {
    HeaderMap::from_iter([(
        HeaderName::from_static(name),
        HeaderValue::from_static(value),
    )])
}

fn find_attr(log_line: &Map<String, Value>, attr: &str) -> Option<String> {
    log_line
        .get(attr)
        .and_then(Value::as_str)
        .map(|s| s.to_string())
}

fn req_id_of(log_line: &Map<String, Value>) -> Option<String> {
    find_attr(log_line, "request_id").map(|id| id.to_string())
}

fn log_line<'a>(capture: &'a StdOutCaptureBridge, msg: &str) -> &'a Map<String, Value> {
    capture
        .by_message(msg)
        .unwrap_or_else(|| panic!("missing log line: {msg}"))
}

fn log_line_by_target<'a>(
    capture: &'a StdOutCaptureBridge,
    target: &str,
) -> &'a Map<String, Value> {
    capture
        .lines_json
        .iter()
        .find(|v| v.get("target").is_some_and(|v| v == target))
        .unwrap_or_else(|| panic!("missing log line: {target}"))
}

/// This test is a bit dumb, but the goal is to confirm that just running the logging setup without OTEL enabled
/// does not cause OTEL to kick in.
/// Also, it makes sure that enabling OTEL doesn't cause the spans to become over noisy.
#[ntex::test]
async fn test_log_contents_with_just_logging_enabled() {
    let (_subgraphs, router) = setup_router(router_with_stdout_logging("text", "info")).await;

    let stdout_log = router
        .send_graphql_request(TEST_QUERY, None, None)
        .capture_stdout_lines()
        .await;

    assert_eq!(
        stdout_log
            .iter()
            .filter(|line| line.contains(" router::request:"))
            .count(),
        LOG_LINES_BASELINE
    );
}

#[ntex::test]
async fn test_log_contents_with_otel_also_enabled() {
    let otlp_collector = OtlpCollector::start()
        .await
        .expect("Failed to start OTLP collector");
    let _insta_settings_guard = otlp_collector.insta_filter_settings().bind_to_scope();
    let otlp_endpoint = otlp_collector.http_traces_endpoint();

    let (_subgraphs, router) = setup_router(router_with_telemetry(&format!(
        "\
telemetry:
  tracing:
    exporters:
      - kind: otlp
        endpoint: {otlp_endpoint}
        protocol: http
        batch_processor:
          scheduled_delay: 50ms
          max_export_timeout: 2s
log:
  level: info
"
    )))
    .await;

    let stdout_log = router
        .send_graphql_request(TEST_QUERY, None, None)
        .capture_stdout_lines()
        .await;

    assert_eq!(
        stdout_log
            .iter()
            .filter(|line| line.contains(" router::request:"))
            .count(),
        LOG_LINES_BASELINE
    );
}

#[ntex::test]
async fn should_output_json_correctly() {
    let (_subgraphs, router) = setup_router(router_with_stdout_logging("json", "info")).await;

    // Just checking for existence here, if the messages got parsed correctly, then we are all good in terms of json structure
    let _stdout_log = router
        .send_graphql_request(TEST_QUERY, None, None)
        .capture_stdout_json()
        .await;
}

#[ntex::test]
async fn request_identifiers_detection() {
    let (_subgraphs, router) = setup_router(router_with_stdout_logging("json", "debug")).await;

    let attr_from_request = async |attr: &str, headers: HeaderMap| -> Option<String> {
        let stdout_log = router
            .send_graphql_request(TEST_QUERY, None, Some(headers))
            .capture_stdout_json()
            .await;

        find_attr(log_line(&stdout_log, LOG_HTTP_REQUEST_START), attr)
    };

    // No request ID specified, use a generated one to make request logs identifiable
    let req_id = attr_from_request("request_id", HeaderMap::new()).await;
    assert!(!req_id.is_none());

    // Request ID specified, verify it appears in the logs
    let req_id = attr_from_request("request_id", single_header("x-request-id", "abc")).await;
    assert_eq!(req_id, Some("abc".to_string()));

    // Trace ID specified via traceparent
    let trace_id =
        attr_from_request("trace_id", single_header("traceparent", TRACEPARENT_VALUE)).await;
    assert_eq!(trace_id, Some(TRACEPARENT_TRACE_ID.to_string()));
}

#[ntex::test]
async fn request_id_correlated_in_nested_log_lines() {
    let (_subgraphs, router) = setup_router(router_with_stdout_logging("json", "debug")).await;

    let stdout_log = router
        .send_graphql_request(TEST_QUERY, None, None)
        .capture_stdout_json()
        .await;

    let http_start = log_line(&stdout_log, LOG_HTTP_REQUEST_START);
    let http_end = log_line(&stdout_log, LOG_HTTP_REQUEST_COMPLETED);
    let gql_start = log_line(&stdout_log, LOG_GRAPHQL_REQUEST_START);
    let gql_end = log_line(&stdout_log, LOG_GRAPHQL_REQUEST_COMPLETED);
    let subgraph_start = log_line(&stdout_log, LOG_SUBGRAPH_REQUEST_START);
    let subgraph_end = log_line(&stdout_log, LOG_SUBGRAPH_REQUEST_COMPLETED);

    assert_eq!(req_id_of(http_start), req_id_of(http_end));
    assert_eq!(req_id_of(http_start), req_id_of(gql_start));
    assert_eq!(req_id_of(http_start), req_id_of(subgraph_start));
    assert_eq!(req_id_of(gql_start), req_id_of(gql_end));
    assert_eq!(req_id_of(subgraph_start), req_id_of(subgraph_end));
}

#[ntex::test]
async fn json_log_req_summary() {
    let (_subgraphs, router) = setup_router(router_with_stdout_logging("json", "info")).await;

    // valid query
    let stdout_log = router
        .send_graphql_request(TEST_QUERY, None, None)
        .capture_stdout_json()
        .await;
    let req_summary = log_line_by_target(&stdout_log, targets::SUMMARY);
    assert_json_snapshot!(req_summary, {
      ".timestamp" => "[timestamp]",
      ".request_id" => "[req_id]",
      ".duration_ms" => "[duration_ms]"
    }, @r#"
    {
      "duration_ms": "[duration_ms]",
      "error_count": 0,
      "involved_subgraphs": "accounts",
      "level": "INFO",
      "operation_hash": "e92177e49c0010d4e52929531ebe30c9",
      "operation_type": "query",
      "partial_response": false,
      "payload_bytes": 86,
      "request_id": "[req_id]",
      "response_mode": "single",
      "status_code": 200,
      "subgraph_requests": 1,
      "supergraph_name": "default",
      "target": "router::request",
      "timestamp": "[timestamp]"
    }
    "#);

    // bad query
    let stdout_log = router
        .send_graphql_request("{", None, None)
        .capture_stdout_json()
        .await;
    let req_summary = log_line_by_target(&stdout_log, targets::SUMMARY);
    assert_json_snapshot!(req_summary, {
      ".timestamp" => "[timestamp]",
      ".request_id" => "[req_id]",
      ".duration_ms" => "[duration_ms]"
    }, @r#"
    {
      "duration_ms": "[duration_ms]",
      "error_code": "GRAPHQL_PARSE_FAILED",
      "error_count": 1,
      "involved_subgraphs": "",
      "level": "INFO",
      "partial_response": false,
      "payload_bytes": 167,
      "request_id": "[req_id]",
      "response_mode": "single",
      "status_code": 400,
      "subgraph_requests": 0,
      "supergraph_name": "default",
      "target": "router::request",
      "timestamp": "[timestamp]"
    }
    "#);

    // bad http req
    let stdout_log = router
        .send_post_request("/graphql", json!({}), None)
        .capture_stdout_json()
        .await;
    let req_summary = log_line_by_target(&stdout_log, targets::SUMMARY);
    assert_json_snapshot!(req_summary, {
      ".timestamp" => "[timestamp]",
      ".request_id" => "[req_id]",
      ".duration_ms" => "[duration_ms]"
    }, @r#"
    {
      "duration_ms": "[duration_ms]",
      "error_code": "MISSING_QUERY_PARAM",
      "error_count": 1,
      "involved_subgraphs": "",
      "level": "INFO",
      "partial_response": false,
      "payload_bytes": 101,
      "request_id": "[req_id]",
      "response_mode": "single",
      "status_code": 400,
      "subgraph_requests": 0,
      "supergraph_name": "default",
      "target": "router::request",
      "timestamp": "[timestamp]"
    }
    "#);
}

/// The request summary records which algorithm the client-facing response was compressed
/// with, plus the compressed wire size (`response_bytes`) alongside the uncompressed size
/// (`payload_bytes`). This exercises both response-compression code paths, which emit the
/// summary at different times: `gzip` streams through an encoder (summary emitted on body
/// drop), while `br` buffers the whole body up front (summary emitted after compression), so
/// both must record the encoding and compressed size *before* the summary is emitted.
#[ntex::test]
async fn json_log_req_summary_records_response_compression() {
    // `min_size: 1B` so even the tiny test response gets compressed.
    let builder = router_with_telemetry(
        "\
log:
  level: info
  format: json
traffic_shaping:
  router:
    compression:
      response:
        min_size: 1B
",
    );
    let (_subgraphs, router) = setup_router(builder).await;

    for algorithm in ["gzip", "br"] {
        let stdout_log = router
            .send_graphql_request(
                TEST_QUERY,
                None,
                Some(single_header("accept-encoding", algorithm)),
            )
            .capture_stdout_json()
            .await;

        let req_summary = log_line_by_target(&stdout_log, targets::SUMMARY);
        assert_eq!(
            find_attr(req_summary, "response_compression").as_deref(),
            Some(algorithm),
            "summary should record the `{algorithm}` encoding the response was compressed with"
        );

        let response_bytes = req_summary
            .get("response_bytes")
            .and_then(Value::as_i64)
            .unwrap_or_else(|| panic!("`{algorithm}` summary should record `response_bytes`"));
        assert!(
            response_bytes > 0,
            "`{algorithm}` compressed size should be positive, got {response_bytes}"
        );
        // The uncompressed size is still reported, and separately from the compressed one.
        assert!(
            req_summary
                .get("payload_bytes")
                .and_then(Value::as_i64)
                .is_some_and(|payload_bytes| payload_bytes > 0),
            "`{algorithm}` summary should still report the uncompressed `payload_bytes`"
        );
    }
}

#[ntex::test]
async fn test_logging_of_subscriptions() {
    let subgraphs = TestSubgraphs::builder()
        .with_http_streaming_subscriptions_protocol(
            subgraphs::HTTPStreamingSubscriptionProtocol::SseOnly,
        )
        .build()
        .start()
        .await;

    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(
            r#"
          supergraph:
              source: file
              path: supergraph.graphql
          subscriptions:
              enabled: true
          log:
              level: debug
              format: json
          "#,
        )
        .build()
        .start()
        .await;

    let (stdout_log, status) = async {
        let res = router
            .send_graphql_request(
                r#"
              subscription {
                  reviewAdded(intervalInMs: 0) {
                      product {
                          upc
                      }
                  }
              }
              "#,
                None,
                some_header_map! {
                    http::header::ACCEPT => "text/event-stream"
                },
            )
            .await;

        let status = res.status();
        res.body().await.expect("stream body");
        status
    }
    .capture_stdout_json_and_result()
    .await;

    assert_eq!(status, 200, "Expected 200 OK");

    let lines = stdout_log
        .lines_json
        .iter()
        .filter(|v| v.get("target").is_some_and(|v| v == targets::SUMMARY))
        .collect::<Vec<_>>();

    assert_eq!(lines.len(), 1);

    assert_json_snapshot!(lines.get(0).unwrap(), {
      ".timestamp" => "[timestamp]",
      ".request_id" => "[req_id]",
      ".duration_ms" => "[duration_ms]"
    }, @r#"
    {
      "duration_ms": "[duration_ms]",
      "error_count": 0,
      "involved_subgraphs": "reviews",
      "level": "INFO",
      "operation_hash": "a1424d79e11713f359a9772c62e72b7a",
      "operation_type": "subscription",
      "partial_response": false,
      "payload_bytes": 765,
      "request_id": "[req_id]",
      "response_mode": "stream",
      "status_code": 200,
      "subgraph_requests": 1,
      "supergraph_name": "default",
      "target": "router::request",
      "timestamp": "[timestamp]"
    }
    "#);
}

#[ntex::test]
async fn should_report_correct_duration_for_stream_subscription() {
    use futures::StreamExt;

    let subgraphs = TestSubgraphs::builder()
        .with_http_streaming_subscriptions_protocol(
            subgraphs::HTTPStreamingSubscriptionProtocol::SseOnly,
        )
        .build()
        .start()
        .await;

    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(
            r#"
          supergraph:
              source: file
              path: supergraph.graphql
          subscriptions:
              enabled: true
          log:
              level: info
              format: json
          "#,
        )
        .build()
        .start()
        .await;

    let (stdout_log, stream_lifetime) = async {
        let mut res = router
            .send_graphql_request(
                r#"
              subscription {
                  reviewAdded(intervalInMs: 100) {
                      id
                      author {
                        name
                      }
                  }
              }
              "#,
                None,
                some_header_map! {
                    http::header::ACCEPT => "text/event-stream",
                    "x-request-id" => "123",
                },
            )
            .await;

        assert_eq!(res.status(), 200, "Expected 200 OK");

        let started_at = std::time::Instant::now();
        let mut body = Vec::new();
        while let Some(chunk) = res.next().await {
            body.extend_from_slice(&chunk.expect("stream chunk"));
        }
        let elapsed = started_at.elapsed();

        let body_str = String::from_utf8(body).unwrap();
        assert!(
            body_str.contains("event: complete"),
            "stream did not complete: {body_str}"
        );

        elapsed
    }
    .capture_stdout_json_and_result()
    .await;

    let stream_lifetime_ms = stream_lifetime.as_millis() as u64;
    assert!(
        stream_lifetime_ms >= 500,
        "test setup: expected the stream to stay open for a while, got {stream_lifetime_ms}ms"
    );

    let req_summary = log_line_by_target(&stdout_log, targets::SUMMARY);

    assert_json_snapshot!(req_summary, {
      ".timestamp" => "[timestamp]",
      ".duration_ms" => "[duration_ms]"
    }, @r#"
    {
      "duration_ms": "[duration_ms]",
      "error_count": 0,
      "involved_subgraphs": "accounts,reviews",
      "level": "INFO",
      "operation_hash": "c50dfe39a0ad9aa5c81975d677b2c072",
      "operation_type": "subscription",
      "partial_response": false,
      "payload_bytes": 1009,
      "request_id": "123",
      "response_mode": "stream",
      "status_code": 200,
      "subgraph_requests": 12,
      "supergraph_name": "default",
      "target": "router::request",
      "timestamp": "[timestamp]"
    }
    "#);

    let duration_ms = req_summary
        .get("duration_ms")
        .and_then(Value::as_u64)
        .expect("duration_ms must be a number");

    assert!(
        duration_ms >= stream_lifetime_ms,
        "expected the reported duration_ms ({duration_ms}) to cover the real stream lifetime ({stream_lifetime_ms}ms)"
    );
}

#[ntex::test]
async fn json_log_default_attrs() {
    let (_subgraphs, router) = setup_router(router_with_stdout_logging("json", "debug")).await;

    let stdout_log = router
        .send_graphql_request(TEST_QUERY, None, None)
        .capture_stdout_json()
        .await;

    let http_start = log_line(&stdout_log, LOG_HTTP_REQUEST_START);
    let http_end = log_line(&stdout_log, LOG_HTTP_REQUEST_COMPLETED);
    let gql_start = log_line(&stdout_log, LOG_GRAPHQL_REQUEST_START);
    let gql_end = log_line(&stdout_log, LOG_GRAPHQL_REQUEST_COMPLETED);
    let subgraph_start = log_line(&stdout_log, LOG_SUBGRAPH_REQUEST_START);
    let subgraph_end = log_line(&stdout_log, LOG_SUBGRAPH_REQUEST_COMPLETED);

    assert_json_snapshot!(http_start, {
      ".timestamp" => "[timestamp]",
      ".request_id" => "[req_id]"
    }, @r#"
    {
      "accept": "application/graphql-response+json",
      "content_type": "application/json",
      "level": "DEBUG",
      "message": "http request started",
      "method": "POST",
      "path": "/graphql",
      "query_string": "",
      "request_id": "[req_id]",
      "target": "router::http_server",
      "timestamp": "[timestamp]",
      "user_agent": ""
    }
    "#);

    assert_json_snapshot!(http_end, {
      ".request_id" => "[req_id]",
      ".timestamp" => "[timestamp]",
    }, @r#"
    {
      "level": "DEBUG",
      "message": "http request completed",
      "payload_bytes": 86,
      "request_id": "[req_id]",
      "status_code": 200,
      "target": "router::http_server",
      "timestamp": "[timestamp]"
    }
    "#);

    assert_json_snapshot!(gql_start, {
      ".timestamp" => "[timestamp]",
      ".request_id" => "[req_id]",
    }, @r#"
    {
      "body_size": 45,
      "level": "DEBUG",
      "message": "graphql request started",
      "operation": "{ users { id } }",
      "request_id": "[req_id]",
      "target": "router::graphql_execution",
      "timestamp": "[timestamp]"
    }
    "#);

    assert_json_snapshot!(gql_end, {
      ".timestamp" => "[timestamp]",
      ".request_id" => "[req_id]",
    }, @r#"
    {
      "error_count": 0,
      "level": "DEBUG",
      "message": "graphql request completed",
      "request_id": "[req_id]",
      "target": "router::graphql_execution",
      "timestamp": "[timestamp]"
    }
    "#);

    assert_json_snapshot!(subgraph_start, {
      ".timestamp" => "[timestamp]",
      ".request_id" => "[req_id]",
    }, @r#"
    {
      "dedupe": true,
      "executor": "http",
      "level": "DEBUG",
      "message": "executing subgraph request",
      "operation": "{users{id}}",
      "request_id": "[req_id]",
      "subgraph": "accounts",
      "target": "router::executor",
      "timestamp": "[timestamp]"
    }
    "#);

    assert_json_snapshot!(subgraph_end, {
      ".timestamp" => "[timestamp]",
      ".request_id" => "[req_id]",
    }, @r#"
    {
      "error_count": 0,
      "executor": "http",
      "http_status": 200,
      "level": "DEBUG",
      "message": "subgraph execution completed",
      "partial_response": false,
      "request_id": "[req_id]",
      "subgraph": "accounts",
      "target": "router::executor",
      "timestamp": "[timestamp]"
    }
    "#);
}

#[ntex::test]
async fn step_error_log_has_plain_subgraph_name() {
    let (_subgraphs, router) = setup_router(
        router_with_telemetry(
            "\
log:
  format: json
override_subgraph_urls:
  subgraphs:
    accounts:
      url: http://0.0.0.0:1000/accounts
",
        )
        .capture_logs(),
    )
    .await;

    router
        .send_graphql_request(TEST_QUERY, None, None)
        .await
        .string_body()
        .await;

    let logs = router.logs();
    assert_eq!(
        log_line(&logs, "Error executing step")["subgraph"],
        "accounts"
    );
}

#[ntex::test]
async fn should_allow_to_customize_req_id_header_name() {
    let (_subgraphs, router) = setup_router(router_with_telemetry(
        "\
log:
  format: json
  correlation:
    id_header: x-ray-id
",
    ))
    .await;

    let stdout_log = router
        .send_graphql_request(TEST_QUERY, None, Some(single_header("x-request-id", "123")))
        .capture_stdout_json()
        .await;
    assert_ne!(
        req_id_of(log_line(&stdout_log, LOG_HTTP_REQUEST_START)),
        Some("123".to_string())
    );

    let stdout_log = router
        .send_graphql_request(TEST_QUERY, None, Some(single_header("x-ray-id", "123")))
        .capture_stdout_json()
        .await;
    assert_eq!(
        req_id_of(log_line(&stdout_log, LOG_HTTP_REQUEST_START)),
        Some("123".to_string())
    );
}

#[ntex::test]
async fn should_allow_to_disable_trace_id() {
    let (_subgraphs, router) = setup_router(router_with_telemetry(
        "\
log:
  format: json
  correlation:
    trace_propagation: false
",
    ))
    .await;

    let stdout_log = router
        .send_graphql_request(
            TEST_QUERY,
            None,
            Some(single_header("traceparent", TRACEPARENT_VALUE)),
        )
        .capture_stdout_json()
        .await;
    let http_start = log_line(&stdout_log, LOG_HTTP_REQUEST_START);
    assert!(find_attr(http_start, "trace_id").is_none());
}

#[derive(Default)]
struct TestDebugLogPlugin;

#[async_trait]
impl RouterPlugin for TestDebugLogPlugin {
    type Config = ();

    fn plugin_name() -> &'static str {
        "test_debug_log"
    }

    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        payload.initialize_plugin_with_defaults()
    }

    fn on_http_request<'req>(
        &self,
        payload: OnHttpRequestHookPayload<'req>,
    ) -> OnHttpRequestHookFuture<'req> {
        Box::pin(async move {
            debug!("i'm just a test");
            set_summary_message("custom summary message from plugin");
            set_summary_attribute("test_debug_log.simple", "hello-from-plugin");
            set_summary_attribute(
                "test_debug_log.nested",
                json!({
                    "flag": true,
                    "count": 3,
                    "tags": ["a", "b"],
                }),
            );
            payload.proceed()
        })
    }
}

#[ntex::test]
async fn plugin_log_lines_are_correlated_with_request_id() {
    let (_subgraphs, router) = setup_router(
        router_with_telemetry(
            "\
log:
  level: debug
  format: json
plugins:
  test_debug_log:
    enabled: true
",
        )
        .register_plugin::<TestDebugLogPlugin>(),
    )
    .await;

    let stdout_log = router
        .send_graphql_request(TEST_QUERY, None, None)
        .capture_stdout_json()
        .await;

    let http_start = log_line(&stdout_log, LOG_HTTP_REQUEST_START);
    let plugin_log = log_line(&stdout_log, "i'm just a test");

    assert_eq!(req_id_of(http_start), req_id_of(plugin_log));
}

#[ntex::test]
async fn plugin_can_record_a_simple_custom_summary_field() {
    let (_subgraphs, router) = setup_router(
        router_with_telemetry(
            "\
log:
  level: info
  format: json
plugins:
  test_debug_log:
    enabled: true
",
        )
        .register_plugin::<TestDebugLogPlugin>(),
    )
    .await;

    let stdout_log = router
        .send_graphql_request(TEST_QUERY, None, None)
        .capture_stdout_json()
        .await;

    let req_summary = log_line_by_target(&stdout_log, targets::SUMMARY);
    assert_eq!(
        find_attr(req_summary, "test_debug_log.simple"),
        Some("hello-from-plugin".to_string())
    );
}

#[ntex::test]
async fn plugin_can_record_a_nested_custom_summary_field() {
    let (_subgraphs, router) = setup_router(
        router_with_telemetry(
            "\
log:
  level: info
  format: json
plugins:
  test_debug_log:
    enabled: true
",
        )
        .register_plugin::<TestDebugLogPlugin>(),
    )
    .await;

    let stdout_log = router
        .send_graphql_request(TEST_QUERY, None, None)
        .capture_stdout_json()
        .await;

    let req_summary = log_line_by_target(&stdout_log, targets::SUMMARY);
    let nested = req_summary
        .get("test_debug_log.nested")
        .expect("missing nested custom summary field");

    assert_eq!(
        nested,
        &serde_json::json!({
            "flag": true,
            "count": 3,
            "tags": ["a", "b"],
        })
    );
}

#[ntex::test]
async fn plugin_can_customize_summary_message() {
    let (_subgraphs, router) = setup_router(
        router_with_telemetry(
            "\
log:
  level: info
  format: json
plugins:
  test_debug_log:
    enabled: true
",
        )
        .register_plugin::<TestDebugLogPlugin>(),
    )
    .await;

    let stdout_log = router
        .send_graphql_request(TEST_QUERY, None, None)
        .capture_stdout_json()
        .await;

    let req_summary = log_line_by_target(&stdout_log, targets::SUMMARY);
    assert_eq!(
        find_attr(req_summary, "message"),
        Some("custom summary message from plugin".to_string())
    );
}

#[derive(Default)]
struct TestSubgraphDurationsPlugin;

#[async_trait]
impl RouterPlugin for TestSubgraphDurationsPlugin {
    type Config = ();

    fn plugin_name() -> &'static str {
        "test_subgraph_durations"
    }

    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        payload.initialize_plugin_with_defaults()
    }

    async fn on_execute<'exec>(
        &'exec self,
        payload: OnExecuteStartHookPayload<'exec>,
    ) -> OnExecuteStartHookResult<'exec> {
        payload.on_end(|mut end_payload: OnExecuteEndHookPayload<'exec>| {
            let subgraph_calls: BTreeMap<String, u64> = get_current_summary()
                .and_then(|summary| {
                    summary
                        .subgraph_calls_duration
                        .lock()
                        .ok()
                        .map(|durations| {
                            durations
                                .iter()
                                .map(|(name, calls)| {
                                    let total_ms = calls.iter().map(|d| d.as_millis() as u64).sum();
                                    (name.clone(), total_ms)
                                })
                                .collect()
                        })
                })
                .unwrap_or_default();

            end_payload.add_extension("subgraph_calls", subgraph_calls);
            end_payload.proceed()
        })
    }
}

#[ntex::test]
async fn plugin_can_report_subgraph_calls_duration_from_summary() {
    let (_subgraphs, router) = setup_router(
        router_with_telemetry(
            "\
log:
  level: info
  format: json
plugins:
  test_subgraph_durations:
    enabled: true
",
        )
        .register_plugin::<TestSubgraphDurationsPlugin>(),
    )
    .await;

    let res = router
        .send_graphql_request(r#"{ topProducts(first: 1) { upc inStock } }"#, None, None)
        .await;

    assert_eq!(res.status(), 200);

    let body = res.json_body().await;
    let subgraph_calls = &body["extensions"]["subgraph_calls"];

    assert_eq!(subgraph_calls.as_object().map(|o| o.len()), Some(2));
    assert!(
        subgraph_calls["inventory"].is_u64(),
        "expected a recorded duration for inventory, got: {subgraph_calls:?}"
    );
    assert!(
        subgraph_calls["products"].is_u64(),
        "expected a recorded duration for products, got: {subgraph_calls:?}"
    );
}

#[derive(Default)]
struct RejectMissingAuthPlugin;

#[async_trait]
impl RouterPlugin for RejectMissingAuthPlugin {
    type Config = ();

    fn plugin_name() -> &'static str {
        "test_reject_missing_auth"
    }

    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        payload.initialize_plugin_with_defaults()
    }

    // Mirrors the auth-check shape from the async_auth plugin example, but rejecting from
    // `on_http_request` itself, before the handler that creates `SummaryOnDrop` ever runs.
    fn on_http_request<'req>(
        &self,
        payload: OnHttpRequestHookPayload<'req>,
    ) -> OnHttpRequestHookFuture<'req> {
        Box::pin(async move {
            let is_graphql_request = payload.router_http_request.path() == "/graphql";
            if is_graphql_request
                && payload
                    .router_http_request
                    .headers()
                    .get("authorization")
                    .is_none()
            {
                return payload.end_with_graphql_error(
                    GraphQLError::from_message_and_code("Unauthorized", "UNAUTHORIZED"),
                    StatusCode::UNAUTHORIZED,
                );
            }

            payload.proceed()
        })
    }
}

// https://github.com/graphql-hive/router/issues/1448
#[ntex::test]
async fn summary_is_emitted_for_requests_rejected_by_on_http_request() {
    let (_subgraphs, router) = setup_router(
        router_with_telemetry(
            "\
log:
  level: info
  format: json
plugins:
  test_reject_missing_auth:
    enabled: true
",
        )
        .register_plugin::<RejectMissingAuthPlugin>(),
    )
    .await;

    let (stdout_log, status) = async { router.send_graphql_request(TEST_QUERY, None, None).await }
        .capture_stdout_json_and_result()
        .await;

    assert_eq!(status.status(), StatusCode::UNAUTHORIZED);

    let req_summary = stdout_log
        .lines_json
        .iter()
        .find(|v| v.get("target").is_some_and(|v| v == targets::SUMMARY));

    assert!(
        req_summary.is_some(),
        "expected a summary log line even for a request rejected by on_http_request, got lines: {:#?}",
        stdout_log.lines_json
    );
}

// Regression test for a templated `graphql_endpoint` (e.g. `/{tenant}/graphql`): a naive
// `req.path() == graphql_path` string comparison never matches a literal request path against
// a pattern, so the summary/HTTP_SERVER logging would silently never fire.
#[ntex::test]
async fn summary_is_emitted_for_templated_graphql_path() {
    let (_subgraphs, router) = setup_router(router_with_telemetry(
        "\
http:
  graphql_endpoint: /{tenant}/graphql
log:
  level: info
  format: json
",
    ))
    .await;

    let (stdout_log, res) = async {
        router
            .send_post_request("/acme/graphql", json!({ "query": TEST_QUERY }), None)
            .await
    }
    .capture_stdout_json_and_result()
    .await;

    assert!(res.status().is_success(), "Expected 200 OK");

    let req_summary = stdout_log
        .lines_json
        .iter()
        .find(|v| v.get("target").is_some_and(|v| v == targets::SUMMARY));

    assert!(
        req_summary.is_some(),
        "expected a summary log line for a templated graphql_endpoint, got lines: {:#?}",
        stdout_log.lines_json
    );
}

#[ntex::test]
async fn req_summary_counts_the_calls_of_deferred_parts() {
    let (_subgraphs, router) = setup_router(router_with_telemetry(
        "defer:\n  enabled: true\nlog:\n  level: info\n  format: json\n",
    ))
    .await;

    // `reviews` is only called for the deferred part, after the handler returned
    let stdout_log = async {
        let response = router
            .send_graphql_request(
                "{ me { id ... @defer { reviews { id } } } }",
                None,
                Some(single_header("accept", "multipart/mixed")),
            )
            .await;
        response.string_body().await
    }
    .capture_stdout_json()
    .await;
    let req_summary = log_line_by_target(&stdout_log, targets::SUMMARY);
    assert_eq!(req_summary["subgraph_requests"], 2);
    assert_eq!(req_summary["involved_subgraphs"], "accounts,reviews");
}

#[ntex::test]
async fn deferred_fetch_logs_are_correlated_with_the_request() {
    let (_subgraphs, router) = setup_router(
        router_with_telemetry("defer:\n  enabled: true\nlog:\n  level: debug\n  format: json\n")
            .capture_logs(),
    )
    .await;

    router
        .send_graphql_request(
            "{ me { id ... @defer { reviews { id } } } }",
            None,
            some_header_map! {
                http::header::ACCEPT => "multipart/mixed",
                "traceparent" => TRACEPARENT_VALUE,
            },
        )
        .await
        .string_body()
        .await;

    let logs = router.logs();
    let http_start = log_line(&logs, LOG_HTTP_REQUEST_START);
    // `reviews` is only called for the deferred part
    let deferred = logs
        .lines_json
        .iter()
        .find(|log| {
            log.get("message")
                .is_some_and(|m| m == LOG_SUBGRAPH_REQUEST_START)
                && log.get("subgraph").is_some_and(|s| s == "reviews")
        })
        .expect("missing log line of the deferred fetch");
    assert!(req_id_of(http_start).is_some());
    assert_eq!(req_id_of(deferred), req_id_of(http_start));
    assert_eq!(
        find_attr(deferred, "trace_id"),
        Some(TRACEPARENT_TRACE_ID.to_string())
    );
}

#[ntex::test]
async fn ws_req_summary_counts_the_calls_of_deferred_parts() {
    use futures::StreamExt;
    use hive_router::executor::executors::{
        graphql_transport_ws::SubscribePayload, websocket_client::WsClient,
    };

    let (_subgraphs, router) = setup_router(router_with_telemetry(
        "defer:\n  enabled: true\nwebsocket:\n  enabled: true\nlog:\n  level: info\n  format: json\n",
        )
        .capture_logs(),
    )
    .await;
    let mut client = WsClient::new(router.ws().await)
        .init(None, DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT)
        .await
        .expect("Failed to init WsClient");
    let mut stream = client
        .subscribe(
            SubscribePayload {
                query: "{ me { id ... @defer { reviews { id } } } }".into(),
                ..Default::default()
            },
            None,
        )
        .await
        .expect("Failed to subscribe");
    while stream.next().await.is_some() {}

    // the summary goes out once the spawned parts are done, right after `complete`
    let summary = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(summary) = router
                .logs()
                .lines_json
                .into_iter()
                .find(|v| v.get("target").is_some_and(|v| v == targets::SUMMARY))
            {
                return summary;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("missing summary log line");
    // `reviews` is only called for the deferred part
    assert_eq!(summary["subgraph_requests"], 2);
    assert_eq!(summary["involved_subgraphs"], "accounts,reviews");
}
