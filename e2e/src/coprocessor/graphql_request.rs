use sonic_rs::json;
use sonic_rs::JsonValueTrait;

use crate::testkit::{coprocessor::TestCoprocessor, ClientResponseExt, TestRouter, TestSubgraphs};

#[ntex::test]
/// This test checks that graphql.request sends GraphQL inputs inside a nested body object,
/// and that only selected fields are present there.
async fn uses_nested_body_with_selected_fields() {
    let subgraphs = TestSubgraphs::builder().build().start().await;
    let mut coprocessor = TestCoprocessor::new().await;
    let host = coprocessor.host_with_port();

    let request_stage_mock = coprocessor
        .mock_stage_with_matcher("graphql.request", |payload| {
            // Only `query` and `extensions` should be present
            if payload.pointer(&["body", "extensions"]).is_none() {
                return false;
            }
            if payload.pointer(&["body", "query"]).is_none() {
                return false;
            }

            // `variables` and `operationName` should be absent
            payload.pointer(&["body", "variables"]).is_none()
                && payload.pointer(&["body", "operationName"]).is_none()
        })
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(json!({"version": 1, "control": "continue"}).to_string())
        .expect(1)
        .create();

    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(format!(
            r#"
                supergraph:
                  source: file
                  path: supergraph.graphql
                coprocessor:
                  url: http://{host}/coprocessor
                  protocol: http1
                  stages:
                    graphql:
                      request:
                        include:
                          body: [query, extensions]
                "#
        ))
        .build()
        .start()
        .await;

    let response = router
        .serv()
        .post(router.graphql_path())
        .content_type("application/json")
        .send_json(&json!({
          "query": "{ topProducts(first:1) { name } }",
          "extensions": { "persisted": true }
        }))
        .await
        .expect("failed to send graphql request");

    insta::assert_snapshot!(response.json_body_string_pretty_stable().await, @r#"
        {
          "data": {
            "topProducts": [
              {
                "name": "Table"
              }
            ]
          }
        }
        "#);
    assert!(
        response.status().is_success(),
        "router should return successful response"
    );

    request_stage_mock.assert_async().await;
}

#[ntex::test]
async fn does_not_send_body_when_include_body_false() {
    let subgraphs = TestSubgraphs::builder().build().start().await;
    let mut coprocessor = TestCoprocessor::new().await;
    let host = coprocessor.host_with_port();

    let request_stage_mock = coprocessor
        .mock_stage_with_matcher("graphql.request", |payload| payload.get("body").is_none())
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(json!({"version": 1, "control": "continue"}).to_string())
        .expect(1)
        .create();

    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(format!(
            r#"
                supergraph:
                  source: file
                  path: supergraph.graphql
                coprocessor:
                  url: http://{host}/coprocessor
                  protocol: http1
                  stages:
                    graphql:
                      request:
                        include:
                          body: false
                "#
        ))
        .build()
        .start()
        .await;

    let response = router
        .send_graphql_request("{ topProducts(first:1) { name } }", None, None)
        .await;

    insta::assert_snapshot!(response.json_body_string_pretty_stable().await, @r#"
        {
          "data": {
            "topProducts": [
              {
                "name": "Table"
              }
            ]
          }
        }
        "#);
    assert!(
        response.status().is_success(),
        "router should return successful response"
    );

    request_stage_mock.assert_async().await;
}

#[ntex::test]
/// This test checks that graphql.request applies body mutations returned by coprocessor,
/// even when include.body is false on the outbound request payload.
async fn applies_body_mutation_when_include_body_false() {
    let subgraphs = TestSubgraphs::builder().build().start().await;
    let mut coprocessor = TestCoprocessor::new().await;
    let host = coprocessor.host_with_port();

    let request_stage_mock = coprocessor
        .mock_stage_with_matcher("graphql.request", |payload| payload.get("body").is_none())
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "version": 1,
                "control": "continue",
                "body": {
                  "query": "{ topProducts(first:1) { name } }",
                  "extensions":{
                    "coprocessor": true
                  }
                }
              }
            )
            .to_string(),
        )
        .expect(1)
        .create();

    let analysis_stage_mock = coprocessor
        .mock_stage_with_matcher("graphql.analysis", |payload| {
            payload
                .pointer(&["body", "query"])
                .and_then(|query| query.as_str())
                .and_then(|query| {
                    let yes_top_products = query.contains("topProducts");
                    let yes_name = query.contains("name");
                    let no_price = !query.contains("price");

                    (yes_top_products && yes_name && no_price).into()
                })
                == Some(true)
        })
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(json!({"version": 1, "control": "continue"}).to_string())
        .expect(1)
        .create();

    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(format!(
            r#"
                supergraph:
                  source: file
                  path: supergraph.graphql
                coprocessor:
                  url: http://{host}/coprocessor
                  protocol: http1
                  stages:
                    graphql:
                      request:
                        include:
                          body: false
                      analysis:
                        include:
                          body: [query, extensions]
                "#
        ))
        .build()
        .start()
        .await;

    let response = router
        .send_graphql_request("{ topProducts(first:1) { name price } }", None, None)
        .await;

    // It's up to the coprocessor to return valid response.
    insta::assert_snapshot!(response.json_body_string_pretty_stable().await, @r#"
        {
          "data": {
            "topProducts": [
              {
                "name": "Table"
              }
            ]
          }
        }
        "#);

    assert!(
        response.status().is_success(),
        "router should accept graphql.request body mutation and return successful response"
    );

    request_stage_mock.assert_async().await;
    analysis_stage_mock.assert_async().await;
}

#[ntex::test]
/// This test checks that graphql.request applies body mutations returned by coprocessor,
/// even when `body` is a stringified JSON value,
/// and even when include.body is false on the outbound request payload.
async fn applies_body_as_string_mutation_when_include_body_false() {
    let subgraphs = TestSubgraphs::builder().build().start().await;
    let mut coprocessor = TestCoprocessor::new().await;
    let host = coprocessor.host_with_port();

    let request_stage_mock = coprocessor
        .mock_stage_with_matcher("graphql.request", |payload| payload.get("body").is_none())
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "version": 1,
                "control": "continue",
                "body": json!({
                  "query": "{ topProducts(first:1) { name } }",
                  "extensions":{
                    "coprocessor": true
                  }
                }).to_string(),
              }
            )
            .to_string(),
        )
        .expect(1)
        .create();

    let analysis_stage_mock = coprocessor
        .mock_stage_with_matcher("graphql.analysis", |payload| {
            if payload
                .pointer(&["body", "extensions", "coprocessor"])
                .and_then(|val| val.as_bool())
                != Some(true)
            {
                return false;
            }

            payload
                .pointer(&["body", "query"])
                .and_then(|query| query.as_str())
                .and_then(|query| {
                    let yes_top_products = query.contains("topProducts");
                    let yes_name = query.contains("name");
                    let no_price = !query.contains("price");

                    (yes_top_products && yes_name && no_price).into()
                })
                == Some(true)
        })
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(json!({"version": 1, "control": "continue"}).to_string())
        .expect(1)
        .create();

    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(format!(
            r#"
                supergraph:
                  source: file
                  path: supergraph.graphql
                coprocessor:
                  url: http://{host}/coprocessor
                  protocol: http1
                  stages:
                    graphql:
                      request:
                        include:
                          body: false
                      analysis:
                        include:
                          body: [query, extensions]
                "#
        ))
        .build()
        .start()
        .await;

    let response = router
        .send_graphql_request("{ topProducts(first:1) { name price } }", None, None)
        .await;

    insta::assert_snapshot!(response.json_body_string_pretty_stable().await, @r#"
        {
          "data": {
            "topProducts": [
              {
                "name": "Table"
              }
            ]
          }
        }
        "#);

    assert!(
        response.status().is_success(),
        "router should accept graphql.request body mutation and return successful response"
    );

    request_stage_mock.assert_async().await;
    analysis_stage_mock.assert_async().await;
}

#[ntex::test]
/// This test checks that graphql.request accepts missing query when mutating body,
/// so body patches are accepted, and the query stays intact.
async fn accepts_body_mutation_without_query() {
    let subgraphs = TestSubgraphs::builder().build().start().await;
    let mut coprocessor = TestCoprocessor::new().await;
    let host = coprocessor.host_with_port();

    let request_stage_mock = coprocessor
        .mock_stage("graphql.request")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!(
            {
              "version": 1,
              "control": "continue",
              "body": {
                "extensions": {
                  "coprocessor": true
                }
              }
            })
            .to_string(),
        )
        .expect(1)
        .create();

    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(format!(
            r#"
                supergraph:
                  source: file
                  path: supergraph.graphql
                coprocessor:
                  url: http://{host}/coprocessor
                  protocol: http1
                  stages:
                    graphql:
                      request:
                        include:
                          body: false
                "#
        ))
        .build()
        .start()
        .await;

    let response = router
        .send_graphql_request("{ topProducts(first:1) { name } }", None, None)
        .await;

    insta::assert_snapshot!(response.json_body_string_pretty_stable().await, @r#"
        {
          "data": {
            "topProducts": [
              {
                "name": "Table"
              }
            ]
          }
        }
        "#);

    assert!(
        response.status().is_success(),
        "router should accept graphql.request body mutation without query"
    );

    let products_requests = subgraphs.get_requests_log("products").unwrap_or_default();
    assert!(
        !products_requests.is_empty(),
        "subgraph request should not run when graphql.request body mutation is invalid"
    );

    request_stage_mock.assert_async().await;
}

#[ntex::test]
/// This test checks that graphql.request rejects empty query values in body mutations,
/// so malformed body patches fail before subgraph execution.
async fn rejects_body_mutation_with_empty_query() {
    let mut coprocessor = TestCoprocessor::new().await;
    let host = coprocessor.host_with_port();

    let request_stage_mock = coprocessor
        .mock_stage("graphql.request")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!(
              {
                "version": 1,
                "control": "continue",
                "body":{
                  "query": "   ",
                  "extensions": {
                    "coprocessor": true
                  }
                }
              }
            )
            .to_string(),
        )
        .expect(1)
        .create();

    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
                supergraph:
                  source: file
                  path: supergraph.graphql
                coprocessor:
                  url: http://{host}/coprocessor
                  protocol: http1
                  stages:
                    graphql:
                      request:
                        include:
                          body: false
                "#
        ))
        .build()
        .start()
        .await;

    let response = router
        .send_graphql_request("{ topProducts(first:1) { name } }", None, None)
        .await;

    // TODO: hide those errors from the client
    insta::assert_snapshot!(response.json_body_string_pretty_stable().await, @r#"
    {
      "errors": [
        {
          "extensions": {
            "code": "COPROCESSOR_INVALID_STAGE_BODY_ERROR"
          },
          "message": "Internal server error"
        }
      ]
    }
    "#);

    assert!(
        !response.status().is_success(),
        "router should reject graphql.request body mutation with empty query"
    );

    request_stage_mock.assert_async().await;
}

#[ntex::test]
/// This test checks that include.headers controls outbound payload only,
/// so graphql.request can still mutate headers even when outbound headers are not included.
async fn applies_headers_mutation_when_include_headers_false() {
    let subgraphs = TestSubgraphs::builder().build().start().await;
    let mut coprocessor = TestCoprocessor::new().await;
    let host = coprocessor.host_with_port();

    let request_stage_mock = coprocessor
        .mock_stage_with_matcher("graphql.request", |payload| {
            payload.get("headers").is_none()
        })
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
              "version": 1,
              "control": "continue",
              "headers": {
                "x-coprocessor-stage": "request-mutated"
              }
            })
            .to_string(),
        )
        .expect(1)
        .create();

    let analysis_stage_mock = coprocessor
        .mock_stage_with_matcher("graphql.analysis", |payload| {
            let headers = payload.get("headers");
            headers
                .and_then(|headers| headers.get("x-coprocessor-stage"))
                .and_then(|value| sonic_rs::to_string(value).ok())
                .is_some_and(|value| {
                    value == "\"request-mutated\"" || value == "[\"request-mutated\"]"
                })
        })
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(json!({"version": 1, "control": "continue"}).to_string())
        .expect(1)
        .create();

    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(format!(
            r#"
                supergraph:
                  source: file
                  path: supergraph.graphql
                coprocessor:
                  url: http://{host}/coprocessor
                  protocol: http1
                  stages:
                    graphql:
                      request:
                        include:
                          headers: false
                      analysis:
                        include:
                          headers: true
                "#
        ))
        .build()
        .start()
        .await;

    let response = router
        .send_graphql_request("{ topProducts(first:1) { name } }", None, None)
        .await;

    insta::assert_snapshot!(response.json_body_string_pretty_stable().await, @r#"
        {
          "data": {
            "topProducts": [
              {
                "name": "Table"
              }
            ]
          }
        }
        "#);

    assert!(
        response.status().is_success(),
        "router should accept graphql.request headers mutation and return successful response"
    );

    request_stage_mock.assert_async().await;
    analysis_stage_mock.assert_async().await;
}

#[ntex::test]
async fn condition_check() {
    let subgraphs = TestSubgraphs::builder().build().start().await;
    let coprocessor = TestCoprocessor::new().await;
    let host = coprocessor.host_with_port();

    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(format!(
            r#"
                supergraph:
                  source: file
                  path: supergraph.graphql
                coprocessor:
                  url: http://{host}/coprocessor
                  protocol: http1
                  stages:
                    graphql:
                      request:
                        condition:
                          expression: .request.method == "GET"
                        include:
                          body: [query, extensions]
                "#
        ))
        .build()
        .start()
        .await;

    let response = router
        .send_graphql_request("{ topProducts(first:1) { name } }", None, None)
        .await;

    insta::assert_snapshot!(response.json_body_string_pretty_stable().await, @r#"
        {
          "data": {
            "topProducts": [
              {
                "name": "Table"
              }
            ]
          }
        }
        "#);
    assert!(
        response.status().is_success(),
        "router should return successful response"
    );
}

mod websocket {
    use futures::StreamExt;
    use hive_router::config::traffic_shaping::DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT;
    use hive_router::executor::executors::{
        graphql_transport_ws::SubscribePayload, websocket_client::WsClient,
    };

    use crate::testkit::{
        non_listening_socket,
        websocket::{subscribe_expect_error, RawWebSocketClient},
    };

    use super::*;

    #[ntex::test]
    /// graphql.request runs for operations sent over WebSocket, and its body mutation is the
    /// operation that gets executed.
    async fn applies_body_mutation_to_websocket_operation() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let mut coprocessor = TestCoprocessor::new().await;
        let host = coprocessor.host_with_port();

        let request_stage_mock = coprocessor
            .mock_stage_with_matcher("graphql.request", |payload| {
                payload
                    .pointer(&["body", "query"])
                    .and_then(|query| query.as_str())
                    .is_some_and(|query| query.contains("price"))
            })
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "version": 1,
                    "control": "continue",
                    "body": { "query": "{ topProducts(first:1) { name } }" }
                })
                .to_string(),
            )
            .expect(1)
            .create();

        let analysis_stage_mock = coprocessor
            .mock_stage_with_matcher("graphql.analysis", |payload| {
                payload
                    .pointer(&["body", "query"])
                    .and_then(|query| query.as_str())
                    .is_some_and(|query| query.contains("name") && !query.contains("price"))
            })
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(json!({"version": 1, "control": "continue"}).to_string())
            .expect(1)
            .create();

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(format!(
                r#"
                supergraph:
                  source: file
                  path: supergraph.graphql
                websocket:
                  enabled: true
                coprocessor:
                  url: http://{host}/coprocessor
                  protocol: http1
                  stages:
                    graphql:
                      request:
                        include:
                          body: [query]
                      analysis:
                        include:
                          body: [query]
                "#
            ))
            .build()
            .start()
            .await;

        let mut client = WsClient::new(router.ws().await)
            .init(None, DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT)
            .await
            .expect("Failed to init WsClient");
        let mut stream = client
            .subscribe(
                SubscribePayload {
                    query: "{ topProducts(first:1) { name price } }".into(),
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("Failed to subscribe")
            .map(|response| response.expect("WebSocket response failed"));

        let response = stream.next().await.expect("Expected a response");
        assert!(
            response.errors.is_none(),
            "unexpected errors: {:?}",
            response.errors
        );
        assert!(stream.next().await.is_none(), "Expected stream to complete");

        request_stage_mock.assert_async().await;
        analysis_stage_mock.assert_async().await;
    }

    #[ntex::test]
    /// With retryable closes disabled, a `graphql.request` break ends the WebSocket
    /// operation with the coprocessor's body.
    async fn break_ends_websocket_operation_with_coprocessor_body() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let mut coprocessor = TestCoprocessor::new().await;
        let host = coprocessor.host_with_port();

        let request_stage_mock = coprocessor
            .mock_stage("graphql.request")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "version": 1,
                    "control": { "break": 401 },
                    "body": {
                        "errors": [
                            {
                                "message": "unauthorized from graphql.request",
                                "extensions": { "code": "COPROCESSOR_REJECTED" }
                            }
                        ]
                    }
                })
                .to_string(),
            )
            .expect(1)
            .create();

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(format!(
                r#"
                supergraph:
                  source: file
                  path: supergraph.graphql
                websocket:
                  enabled: true
                  close_on_retryable_error: false
                coprocessor:
                  url: http://{host}/coprocessor
                  protocol: http1
                  stages:
                    graphql:
                      request: {{}}
                "#
            ))
            .build()
            .start()
            .await;

        let mut client = WsClient::new(router.ws().await)
            .init(None, DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT)
            .await
            .expect("Failed to init WsClient");
        let mut stream = client
            .subscribe(
                SubscribePayload {
                    query: "{ topProducts { name } }".into(),
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("Failed to subscribe")
            .map(|response| response.expect("WebSocket response failed"));

        let response = stream.next().await.expect("Expected a response");
        let errors = response.errors.expect("Expected GraphQL errors");
        assert_eq!(
            errors[0].extensions.code.as_deref(),
            Some("COPROCESSOR_REJECTED")
        );
        assert!(stream.next().await.is_none(), "Expected stream to complete");

        request_stage_mock.assert_async().await;
    }

    #[ntex::test]
    /// With retryable closes disabled, a `graphql.request` break without a body ends the
    /// operation with an error carrying the status and leaves the connection open.
    async fn bodyless_break_ends_websocket_operation_and_keeps_connection() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let mut coprocessor = TestCoprocessor::new().await;
        let host = coprocessor.host_with_port();

        let request_stage_mock = coprocessor
            .mock_stage("graphql.request")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(json!({"version": 1, "control": { "break": 401 }}).to_string())
            .expect(2)
            .create();

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(format!(
                r#"
                supergraph:
                  source: file
                  path: supergraph.graphql
                websocket:
                  enabled: true
                  close_on_retryable_error: false
                coprocessor:
                  url: http://{host}/coprocessor
                  protocol: http1
                  stages:
                    graphql:
                      request: {{}}
                "#
            ))
            .build()
            .start()
            .await;

        let mut client = WsClient::new(router.ws().await)
            .init(None, DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT)
            .await
            .expect("Failed to init WsClient");

        // the second operation only gets an answer if the first one left the connection open
        for _ in 0..2 {
            let errors = subscribe_expect_error(
                &mut client,
                SubscribePayload {
                    query: "{ topProducts { name } }".into(),
                    ..Default::default()
                },
            )
            .await;
            assert_eq!(errors[0].extensions.code.as_deref(), Some("UNAUTHORIZED"));
            assert_eq!(
                errors[0].message,
                "Operation ended with status 401 Unauthorized"
            );
        }

        request_stage_mock.assert_async().await;
    }

    /// A router whose coprocessor at `coprocessor_url` runs the given GraphQL stage, with
    /// `websocket.close_on_retryable_error` on.
    async fn router_closing_on_retryable_errors(
        subgraphs: &TestSubgraphs<crate::testkit::Started>,
        coprocessor_url: &str,
        stage: &str,
    ) -> TestRouter<crate::testkit::Started> {
        TestRouter::builder()
            .with_subgraphs(subgraphs)
            .inline_config(format!(
                r#"
                supergraph:
                  source: file
                  path: supergraph.graphql
                websocket:
                  enabled: true
                  close_on_retryable_error: true
                coprocessor:
                  url: {coprocessor_url}
                  protocol: http1
                  stages:
                    graphql:
                      {stage}: {{}}
                "#
            ))
            .build()
            .start()
            .await
    }

    /// The close code the router ends the connection with after the given stage breaks with `status`.
    async fn close_code_after_break(stage: &str, status: u16) -> Option<u16> {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let mut coprocessor = TestCoprocessor::new().await;
        let host = coprocessor.host_with_port();
        let stage_mock = coprocessor
            .mock_stage(format!("graphql.{stage}"))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(json!({"version": 1, "control": { "break": status }}).to_string())
            .expect(1)
            .create();
        let router = router_closing_on_retryable_errors(
            &subgraphs,
            &format!("http://{host}/coprocessor"),
            stage,
        )
        .await;

        let mut client = RawWebSocketClient::connect(&router).await;
        client.subscribe("1", "{ topProducts { name } }").await;
        let closed = client.until_close().await;
        assert!(closed.texts.is_empty(), "{closed:?}");

        stage_mock.assert_async().await;
        closed.code
    }

    #[ntex::test]
    async fn websocket_operation_closes_on_coprocessor_break_with_503() {
        assert_eq!(close_code_after_break("request", 503).await, Some(4503));
    }

    #[ntex::test]
    async fn websocket_operation_closes_on_coprocessor_break_with_401() {
        assert_eq!(close_code_after_break("request", 401).await, Some(4403));
    }

    #[ntex::test]
    async fn websocket_operation_closes_on_analysis_break_with_401() {
        assert_eq!(close_code_after_break("analysis", 401).await, Some(4403));
    }

    #[ntex::test]
    async fn bodyless_analysis_break_with_400_ends_only_the_websocket_operation() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let mut coprocessor = TestCoprocessor::new().await;
        let host = coprocessor.host_with_port();
        let stage = coprocessor
            .mock_stage("graphql.analysis")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(json!({"version": 1, "control": { "break": 400 }}).to_string())
            .expect(1)
            .create();
        let router = router_closing_on_retryable_errors(
            &subgraphs,
            &format!("http://{host}/coprocessor"),
            "analysis",
        )
        .await;

        let mut client = RawWebSocketClient::connect(&router).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            client.subscribe("1", "{ topProducts { name } }").await;
            assert_eq!(
                client.next_text().await,
                r#"{"type":"error","id":"1","payload":[{"message":"Operation ended with status 400 Bad Request","extensions":{"code":"BAD_REQUEST"}}]}"#
            );
            client.send_text(r#"{"type":"ping"}"#).await;
            assert_eq!(client.next_text().await, r#"{"type":"pong"}"#);
        })
        .await
        .expect("the operation did not end in time");
        stage.assert_async().await;
    }

    #[ntex::test]
    async fn websocket_operation_closes_when_the_coprocessor_is_unreachable() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let (socket, _listener) = non_listening_socket();
        let unreachable = format!("http://{}/coprocessor", socket.local_addr().unwrap());
        let router = router_closing_on_retryable_errors(&subgraphs, &unreachable, "request").await;

        let mut client = RawWebSocketClient::connect(&router).await;
        client.subscribe("1", "{ topProducts { name } }").await;
        let closed = client.until_close().await;

        assert_eq!(closed.code, Some(4503));
        assert_eq!(
            closed.reason.as_deref(),
            Some("Service unavailable: COPROCESSOR_REQUEST_EXECUTION_FAILURE")
        );
    }
}
