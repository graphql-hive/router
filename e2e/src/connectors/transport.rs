use std::{io::Write, sync::Arc, time::Duration};

use axum_server::tls_rustls::RustlsConfig;
use rustls::{
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
    server::WebPkiClientVerifier,
    RootCertStore, ServerConfig,
};
use serde_json::{json, Value};

use crate::testkit::{
    generate_keypair, some_header_map, ClientResponseExt, Gate, ResponseLike, TestRouter,
    TestSubgraphs,
};

#[ntex::test]
async fn should_frame_get_and_delete_bodies_on_the_wire() {
    let mut server = mockito::Server::new_async().await;
    let supergraph = tempfile::NamedTempFile::with_suffix(".graphql").unwrap();
    std::fs::write(
        supergraph.path(),
        include_str!("../../../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql")
            .replace(r#"/plain/{$args.id}""#, r#"/plain", body: "id: $args.id""#)
            .replace(r#"POST: "/update""#, r#"DELETE: "/update""#),
    )
    .unwrap();
    let router = TestRouter::builder()
        .inline_config(format!(
            "supergraph: {{ source: file, path: {} }}",
            supergraph.path().display()
        ))
        .with_subgraphs_url(server.url())
        .build()
        .start()
        .await;
    let empty = server
        .mock("GET", "/anon")
        .match_header("content-length", mockito::Matcher::Missing)
        .match_header("transfer-encoding", mockito::Matcher::Missing)
        .match_body("")
        .with_body(r#""empty""#)
        .create_async()
        .await;
    let body = r#"{"id":"café"}"#;
    for (method, path, query) in [
        ("GET", "/plain", r#"{ anonymous plain(id: "café") }"#),
        (
            "DELETE",
            "/v1/catalog/update?scope=base&scope=source",
            r#"mutation { update(id: "café") }"#,
        ),
    ] {
        let mock = server
            .mock(method, path)
            .match_header("content-length", body.len().to_string().as_str())
            .match_header("transfer-encoding", mockito::Matcher::Missing)
            .match_body(body)
            .with_body(r#""ok""#)
            .create_async()
            .await;
        router.send_graphql_request(query, None, None).await;
        mock.assert_async().await;
    }
    empty.assert_async().await;
}

#[ntex::test]
async fn should_negotiate_and_decode_compressed_responses() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false
            "#,
        )
        .with_subgraphs_url(server.url())
        .build()
        .start()
        .await;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(br#""compressed""#).unwrap();
    let compressed = server
        .mock("GET", "/plain/gzip")
        .match_header("accept-encoding", "gzip, deflate, br, zstd")
        .with_header("content-encoding", "gzip")
        .with_body(encoder.finish().unwrap())
        .create_async()
        .await;
    let invalid = server
        .mock("GET", "/plain/invalid-gzip")
        .with_header("content-encoding", "gzip")
        .with_body(r#""uncompressed""#)
        .create_async()
        .await;
    let no_content = server
        .mock("GET", "/plain/no-content")
        .with_status(204)
        .with_header("content-encoding", "gzip")
        .create_async()
        .await;
    let empty = server
        .mock("GET", "/plain/empty-gzip")
        .with_header("content-encoding", "gzip")
        .with_header("content-length", "0")
        .create_async()
        .await;
    let response = router
        .send_graphql_request(
            r#"{
                decoded: plain(id: "gzip") invalid: plain(id: "invalid-gzip")
                noContent: plain(id: "no-content") empty: plain(id: "empty-gzip")
            }"#,
            None,
            None,
        )
        .await
        .string_body()
        .await;
    let response: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(
        response["data"],
        json!({"decoded":"compressed", "invalid":null, "noContent":null, "empty":null})
    );
    let errors = response["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["path"], json!(["invalid"]));
    assert_eq!(
        errors[0]["extensions"]["code"],
        "CONNECTOR_RESPONSE_INVALID"
    );
    assert_eq!(errors[0]["extensions"]["http"]["status"], 200);
    compressed.assert_async().await;
    invalid.assert_async().await;
    no_content.assert_async().await;
    empty.assert_async().await;
}

#[ntex::test]
async fn should_read_large_bodies_without_a_default_cap() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false
            "#,
        )
        .with_subgraphs_url(server.url())
        .build()
        .start()
        .await;
    let mut large = br#""large""#.to_vec();
    large.resize(16 * 1024 * 1024 + 1, b' ');
    server
        .mock("GET", "/plain/huge")
        .with_body(large)
        .create_async()
        .await;
    server
        .mock("GET", "/plain/small")
        .with_body(r#""ok""#)
        .create_async()
        .await;
    let response = router
        .send_graphql_request(
            r#"{ big: plain(id: "huge") small: plain(id: "small") }"#,
            None,
            None,
        )
        .await;
    insta::assert_snapshot!(response.json_body_string_pretty().await, @r#"
    {
      "data": {
        "big": "large",
        "small": "ok"
      }
    }
    "#);
}

#[ntex::test]
async fn should_run_query_aliases_concurrently_over_http1() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false
            traffic_shaping:
              all:
                allow_only_http2: true
            "#,
        )
        .with_subgraphs_url(server.url())
        .build()
        .start()
        .await;
    let host = server.host_with_port();
    let gate = Gate::default();
    for path in ["/plain/left", "/plain/right"] {
        let wait = gate.waiter();
        server
            .mock("GET", path)
            .match_header("host", host.as_str())
            .with_chunked_body(move |writer| {
                wait(path);
                writer.write_all(br#""ok""#)
            })
            .create_async()
            .await;
    }
    // both responses are held, so both requests can only arrive if they were sent concurrently
    let (response, _) = tokio::time::timeout(
        Duration::from_secs(10),
        futures::future::join(
            async {
                router
                    .send_graphql_request(
                        r#"{ a: plain(id: "left") b: plain(id: "right") }"#,
                        None,
                        None,
                    )
                    .await
                    .json_body_string_pretty()
                    .await
            },
            async {
                gate.arrivals(2).await;
                drop(gate);
            },
        ),
    )
    .await
    .expect("query aliases did not run concurrently");
    insta::assert_snapshot!(response, @r#"
    {
      "data": {
        "a": "ok",
        "b": "ok"
      }
    }
    "#);
}

#[ntex::test]
async fn should_dedupe_connector_queries_until_each_joiners_deadline() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all: { enabled: false }
            traffic_shaping:
              all:
                request_timeout:
                  expression: '.request.headers."x-upstream-timeout"'
                circuit_breaker: { enabled: true }
            telemetry:
              metrics:
                exporters: [{ kind: prometheus, path: /metrics }]
            "#,
        )
        .with_subgraphs_url(server.url())
        .build()
        .start()
        .await;
    for (id, status, body) in [
        ("ok", 200, r#"[{"id":"1"}]"#),
        ("down", 500, r#"{"detail":"unavailable"}"#),
    ] {
        let gate = Gate::default();
        let wait = gate.waiter();
        let upstream = server
            .mock("GET", format!("/v1/catalog/stock/{id}/{id}").as_str())
            .match_query(mockito::Matcher::Any)
            .with_status(status)
            .with_header("x-origin", "bin-1")
            .with_chunked_body(move |writer| {
                wait(id);
                writer.write_all(body.as_bytes())
            })
            .expect(1)
            .create_async()
            .await;
        let query = format!(r#"{{ stock(id: "{id}") {{ id origin }} }}"#);
        let send = async |timeout: &str| {
            router
                .send_graphql_request(
                    &query,
                    None,
                    some_header_map!("x-upstream-timeout" => timeout),
                )
                .await
                .json_body()
                .await
        };
        let (leader, (joiner, expired)) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(send("30s"), async {
                gate.arrivals(1).await;
                // keep the leader in flight until the short-lived joiner gives up
                tokio::join!(send("30s"), async {
                    let expired = send("500ms").await;
                    drop(gate);
                    expired
                })
            })
        })
        .await
        .expect("the joiner waited for the leader's deadline");
        assert_eq!(
            expired["errors"][0]["extensions"]["code"], "GATEWAY_TIMEOUT",
            "{expired}"
        );
        assert_eq!(leader, joiner);
        if status == 200 {
            assert_eq!(
                leader,
                sonic_rs::json!({"data":{"stock":[{"id":"1","origin":"bin-1"}]}})
            );
        } else {
            assert_eq!(
                leader["errors"][0]["extensions"]["code"], "CONNECTOR_FETCH",
                "{leader}"
            );
            assert_eq!(leader["errors"][0]["extensions"]["http"]["status"], 500);
            assert_eq!(leader["errors"][0]["message"], "unavailable");
        }
        upstream.assert_async().await;
    }
    let scrape = router
        .serv()
        .get("/metrics")
        .send()
        .await
        .unwrap()
        .string_body()
        .await;
    let failures = scrape
        .lines()
        .find(|line| line.starts_with("hive_router_circuit_breaker_failures_total{"))
        .expect("breaker failures");
    assert!(failures.ends_with(" 1"), "{failures}");
}

#[ntex::test]
async fn should_take_over_when_the_connector_leader_times_out() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all: { enabled: false }
            traffic_shaping:
              all:
                request_timeout:
                  expression: '.request.headers."x-upstream-timeout"'
            "#,
        )
        .with_subgraphs_url(server.url())
        .build()
        .start()
        .await;
    let gate = Gate::default();
    let wait = gate.waiter();
    let upstream = server
        .mock("GET", "/plain/takeover")
        .with_chunked_body(move |writer| {
            writer.write_all(b" ")?;
            wait("takeover");
            writer.write_all(br#""ok""#)
        })
        .expect(2)
        .create_async()
        .await;
    let send = async |timeout: &str| {
        router
            .send_graphql_request(
                r#"{ plain(id: "takeover") }"#,
                None,
                some_header_map!("x-upstream-timeout" => timeout),
            )
            .await
            .json_body()
            .await
    };
    let (leader, joiner) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            async {
                let response = send("500ms").await;
                gate.release();
                gate.release();
                response
            },
            async {
                gate.arrivals(1).await;
                send("30s").await
            }
        )
    })
    .await
    .expect("the joiner did not take over");
    assert_eq!(leader["errors"][0]["extensions"]["code"], "GATEWAY_TIMEOUT");
    assert_eq!(leader["errors"][0]["extensions"]["http"]["status"], 200);
    assert_eq!(joiner, sonic_rs::json!({"data":{"plain":"ok"}}));
    upstream.assert_async().await;
}

#[ntex::test]
async fn should_not_dedupe_different_connector_headers_mutations_or_disabled_queries() {
    for (method, path, query, enabled, second_header) in [
        (
            "GET",
            "/v1/catalog/stock/default/default",
            "{ stock { id } }",
            true,
            "other",
        ),
        (
            "POST",
            "/v1/catalog/update",
            r#"mutation { update(id: "1") }"#,
            true,
            "same",
        ),
        (
            "GET",
            "/v1/catalog/stock/default/default",
            "{ stock { id } }",
            false,
            "same",
        ),
    ] {
        let mut server = mockito::Server::new_async().await;
        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                supergraph:
                  source: file
                  path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
                traffic_shaping:
                  all: {{ dedupe_enabled: {enabled} }}
                "#,
            ))
            .with_subgraphs_url(server.url())
            .build()
            .start()
            .await;
        let gate = Gate::default();
        let wait = gate.waiter();
        let upstream = server
            .mock(method, path)
            .match_query(mockito::Matcher::Any)
            .with_chunked_body(move |writer| {
                wait(path);
                writer.write_all(b"null")
            })
            .expect(2)
            .create_async()
            .await;
        let send = |track: &str| {
            router.send_graphql_request(query, None, some_header_map!("x-client-track" => track))
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(send("same"), send(second_header), async {
                gate.arrivals(2).await;
                drop(gate);
            });
        })
        .await
        .unwrap_or_else(|_| panic!("expected two calls for {query}, dedupe_enabled: {enabled}"));
        upstream.assert_async().await;
    }
}

#[ntex::test]
async fn should_not_inherit_insecure_subgraph_tls() {
    let ca = generate_keypair().await;
    let tls = RustlsConfig::from_pem_file(&ca.cert_file_path, &ca.key_file_path)
        .await
        .unwrap();
    let upstream = TestSubgraphs::builder()
        .with_rustls_config(tls)
        .with_on_request(|request| {
            assert_eq!(request.path, "/anon");
            Some(ResponseLike::new(
                http::StatusCode::OK,
                Some(r#""trusted""#.into()),
                None,
            ))
        })
        .build()
        .start()
        .await;
    let connector_tls = format!(
        r#"
              connector:
                sources:
                  warehouse.anonymous:
                    tls:
                      cert_file: "{}"
        "#,
        ca.cert_file_path
    );
    for trusted in [false, true] {
        let source_settings = if trusted { &connector_tls } else { "" };
        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false
            traffic_shaping:
              all:
                tls:
                  insecure_skip_ca_verification: true
            {source_settings}
            "#,
            ))
            .with_subgraphs(&upstream)
            .build()
            .start()
            .await;
        let response = router
            .send_graphql_request("{ anonymous }", None, None)
            .await
            .json_body()
            .await;
        if trusted {
            assert_eq!(response, sonic_rs::json!({"data":{"anonymous":"trusted"}}));
        } else {
            assert_eq!(
                response["errors"][0]["extensions"]["code"], "HTTP_CLIENT_ERROR",
                "{response}"
            );
        }
    }
}

#[ntex::test]
async fn should_map_an_open_circuit_breaker_to_the_root_alias() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false
            traffic_shaping:
              all:
                circuit_breaker:
                  enabled: true
                  volume_threshold: 3
                  error_threshold: 50%
                  reset_timeout: 1h
            "#,
        )
        .with_subgraphs_url(server.url())
        .build()
        .start()
        .await;
    let unavailable = server
        .mock("GET", "/plain/unavailable")
        .with_status(503)
        .with_body("null")
        .expect(4)
        .create_async()
        .await;
    let query = r#"{ lookup: plain(id: "unavailable") local(value: "ok") }"#;
    for expected in [
        "CONNECTOR_FETCH",
        "CONNECTOR_FETCH",
        "CONNECTOR_FETCH",
        "CONNECTOR_FETCH",
        "REQUEST_CIRCUIT_BREAKER_OPEN",
    ] {
        let response = router
            .send_graphql_request(query, None, None)
            .await
            .json_body()
            .await;
        let response: Value = serde_json::from_str(&response.to_string()).unwrap();
        assert_eq!(response["data"], json!({"lookup":null,"local":"ok"}));
        assert_eq!(response["errors"][0]["path"], json!(["lookup"]));
        assert_eq!(
            response["errors"][0]["extensions"]["code"], expected,
            "{response}"
        );
    }
    unavailable.assert_async().await;
}

#[ntex::test]
async fn should_open_the_circuit_on_malformed_success_responses() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false
            traffic_shaping:
              all:
                circuit_breaker:
                  enabled: true
                  volume_threshold: 3
                  error_threshold: 50%
                  reset_timeout: 30s
            "#,
        )
        .with_subgraphs_url(server.url())
        .build()
        .start()
        .await;
    let malformed = server
        .mock("GET", "/plain/malformed")
        .with_header("content-type", "application/json")
        .with_body("not json")
        .expect(4)
        .create_async()
        .await;
    for expected in [
        "CONNECTOR_RESPONSE_INVALID",
        "CONNECTOR_RESPONSE_INVALID",
        "CONNECTOR_RESPONSE_INVALID",
        "CONNECTOR_RESPONSE_INVALID",
        "REQUEST_CIRCUIT_BREAKER_OPEN",
    ] {
        let response = router
            .send_graphql_request(r#"{ plain(id: "malformed") }"#, None, None)
            .await
            .string_body()
            .await;
        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(
            response["errors"][0]["extensions"]["code"], expected,
            "{response}"
        );
    }
    malformed.assert_async().await;
}

#[ntex::test]
async fn should_share_the_circuit_breaker_of_a_source() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false
            traffic_shaping:
              all:
                circuit_breaker:
                  enabled: true
                  volume_threshold: 3
                  error_threshold: 50%
                  reset_timeout: 1h
            "#,
        )
        .with_subgraphs_url(server.url())
        .build()
        .start()
        .await;
    let stock = server
        .mock("GET", "/v1/catalog/stock/down/down")
        .match_query(mockito::Matcher::Any)
        .with_status(503)
        .with_body("null")
        .expect(4)
        .create_async()
        .await;
    let verdict = server
        .mock("GET", "/v1/catalog/verdict/down")
        .match_query(mockito::Matcher::Any)
        .expect(0)
        .create_async()
        .await;
    let anonymous = server
        .mock("GET", "/anon")
        .with_body(r#""ok""#)
        .expect(1)
        .create_async()
        .await;
    for _ in 0..4 {
        router
            .send_graphql_request(r#"{ stock(id: "down") { id } }"#, None, None)
            .await;
    }
    let response = router
        .send_graphql_request(r#"{ verdict(id: "down") anonymous }"#, None, None)
        .await
        .json_body()
        .await;
    assert_eq!(
        response["data"],
        sonic_rs::json!({"verdict":null,"anonymous":"ok"})
    );
    assert_eq!(
        response["errors"][0]["extensions"]["code"], "REQUEST_CIRCUIT_BREAKER_OPEN",
        "{response}"
    );
    stock.assert_async().await;
    verdict.assert_async().await;
    anonymous.assert_async().await;
}

#[ntex::test]
async fn should_reject_on_an_open_circuit_without_waiting_for_a_slot() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false
            traffic_shaping:
              max_connections_per_host: 1
              all:
                circuit_breaker:
                  enabled: true
                  volume_threshold: 3
                  error_threshold: 50%
                  reset_timeout: 1h
            "#,
        )
        .with_subgraphs_url(server.url())
        .build()
        .start()
        .await;
    let unavailable = server
        .mock("GET", "/plain/unavailable")
        .with_status(503)
        .with_body("null")
        .expect(4)
        .create_async()
        .await;
    let gate = Gate::default();
    let wait = gate.waiter();
    server
        .mock("GET", "/inspection/held")
        .with_chunked_body(move |writer| {
            wait("held");
            writer.write_all(br#"{"accepted":true,"answer":"ok"}"#)
        })
        .create_async()
        .await;
    let query = r#"{ plain(id: "unavailable") }"#;
    for _ in 0..4 {
        router.send_graphql_request(query, None, None).await;
    }
    // another connector on the same host holds the only slot while the open circuit is hit
    let (held, response) = futures::future::join(
        async {
            router
                .send_graphql_request(r#"{ inspection(id: "held") }"#, None, None)
                .await
                .json_body()
                .await
        },
        async {
            gate.arrivals(1).await;
            let response = tokio::time::timeout(Duration::from_secs(5), async {
                router
                    .send_graphql_request(query, None, None)
                    .await
                    .json_body()
                    .await
            })
            .await
            .expect("the open circuit waited for a connection slot");
            drop(gate);
            response
        },
    )
    .await;
    assert_eq!(
        response["errors"][0]["extensions"]["code"], "REQUEST_CIRCUIT_BREAKER_OPEN",
        "{response}"
    );
    assert_eq!(held, sonic_rs::json!({"data":{"inspection":"ok"}}));
    unavailable.assert_async().await;
}

#[ntex::test]
async fn should_map_timeouts_to_the_root_alias() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false
            traffic_shaping:
              all:
                request_timeout: 100ms
            "#,
        )
        .with_subgraphs_url(server.url())
        .build()
        .start()
        .await;
    let url = server.url();
    // the response is held until the router gave up, so the timeout always fires
    let gate = Gate::default();
    let wait = gate.waiter();
    server
        .mock("GET", "/plain/secret")
        .with_chunked_body(move |writer| {
            wait("secret");
            writer.write_all(b"null")
        })
        .create_async()
        .await;
    let query = r#"{ value: plain(id: "secret") local(value: "ok") }"#;
    let response = router
        .send_graphql_request(query, None, None)
        .await
        .json_body()
        .await;
    drop(gate);
    let value: Value = serde_json::from_str(&response.to_string()).unwrap();
    assert_eq!(value["data"], json!({"value":null,"local":"ok"}));
    assert_eq!(value["errors"][0]["path"], json!(["value"]));
    assert_eq!(value["errors"][0]["extensions"]["code"], "GATEWAY_TIMEOUT");
    assert!(!response.to_string().contains(&url));
}

#[ntex::test]
async fn should_redact_transport_failures() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    // keep owning the port and hang up without a response, so nothing else can answer
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });
    let router = TestRouter::builder()
        .capture_logs()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false
            log: { format: json, filter: 'info,router::http_client=debug' }
            "#,
        )
        .with_subgraphs_url(url.clone())
        .build()
        .start()
        .await;
    let response = router
        .send_graphql_request(r#"{ lookup: plain(id: "private-value") }"#, None, None)
        .await
        .json_body()
        .await;
    let value: Value = serde_json::from_str(&response.to_string()).unwrap();
    assert_eq!(value["data"], json!({"lookup":null}));
    assert_eq!(value["errors"][0]["path"], json!(["lookup"]));
    assert_eq!(
        value["errors"][0]["extensions"]["code"],
        "HTTP_CLIENT_ERROR"
    );
    assert!(!response.to_string().contains(&url));
    assert!(!response.to_string().contains("private-value"));
    let logs = router.logs();
    let failure = logs
        .by_message("connector request failed")
        .expect("connector failure log");
    assert_eq!(failure["target"], "router::http_client");
    assert_eq!(failure["failure"], "Transport");
    assert!(
        failure["reason"]
            .as_str()
            .is_some_and(|reason| !reason.is_empty()),
        "{failure:?}"
    );
    let failure = serde_json::to_string(failure).unwrap();
    assert!(!failure.contains(url.trim_start_matches("http://")));
    assert!(!failure.contains("private-value"));
    let fetch = logs
        .by_message("connector fetch failed")
        .expect("connector fetch failure log");
    assert_eq!(fetch["level"], "ERROR");
    assert_eq!(fetch["target"], "router::graphql_execution");
    assert_eq!(fetch["failure"], "Transport");
    assert_eq!(fetch["failed_calls"], 1);

    // a dynamic origin gets a fixed reason, the cause chain could name the host
    let (host, port) = url.trim_start_matches("http://").rsplit_once(':').unwrap();
    let supergraph = tempfile::NamedTempFile::with_suffix(".graphql").unwrap();
    std::fs::write(
        supergraph.path(),
        include_str!("../../../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql")
            .replace("http://0.0.0.0:4200/v1?scope=base", &format!("http://{{$config.host}}:{port}/v1")),
    )
    .unwrap();
    let router = TestRouter::builder()
        .capture_logs()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: {}
            log: {{ format: json, filter: 'info,router::http_client=debug' }}
            connectors:
              sources:
                warehouse.warehouse:
                  "$config": {{ host: '{host}', version: v1, token: t }}
            "#,
            supergraph.path().display()
        ))
        .build()
        .start()
        .await;
    router
        .send_graphql_request("{ sourceInputs }", None, None)
        .await
        .json_body()
        .await;
    let logs = router.logs();
    let failure = logs
        .by_message("connector request failed")
        .expect("connector failure log");
    assert_eq!(failure["failure"], "Transport");
    assert_eq!(failure["reason"], "send_failed");
}
#[ntex::test]
async fn should_bound_chunked_and_decoded_response_bodies() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false
            limits:
              connector:
                all: { http_max_response_size: 64B }
            "#,
        )
        .with_subgraphs_url(server.url())
        .build()
        .start()
        .await;
    let exact = format!("\"{}\"", "a".repeat(62));
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    write!(gzip, "\"{}\"", "a".repeat(1000)).unwrap();
    let gzip = gzip.finish().unwrap();
    assert!(gzip.len() < 64);
    for (path, encoding, body) in [
        ("exact", "identity", exact.into_bytes()),
        (
            "over",
            "identity",
            format!("\"{}\"", "a".repeat(63)).into_bytes(),
        ),
        ("gzip", "gzip", gzip),
    ] {
        server
            .mock("GET", format!("/plain/{path}").as_str())
            .with_header("content-encoding", encoding)
            .with_chunked_body(move |writer| {
                for chunk in body.chunks(16) {
                    writer.write_all(chunk)?;
                }
                Ok(())
            })
            .create_async()
            .await;
    }
    let response = router
        .send_graphql_request(
            r#"{ exact: plain(id:"exact") encoded: plain(id:"over") decoded: plain(id:"gzip") }"#,
            None,
            None,
        )
        .await
        .string_body()
        .await;
    let response: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(
        response["data"],
        json!({"exact": "a".repeat(62), "encoded": null, "decoded": null})
    );
    let errors = response["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 2);
    for path in ["encoded", "decoded"] {
        assert!(errors.iter().any(|err| err["path"] == json!([path])
            && err["extensions"]["code"] == "CONNECTOR_RESPONSE_SIZE_LIMIT_EXCEEDED"));
    }
}

#[ntex::test]
async fn should_allow_empty_bodies_with_a_zero_byte_cap_without_tripping_the_breaker() {
    let mut upstream = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false

            limits:
              connector:
                all: { http_max_response_size: 0B }
            telemetry:
              metrics:
                exporters: [{ kind: prometheus, path: /metrics }]
            traffic_shaping:
              all:
                circuit_breaker:
                  enabled: true
                  volume_threshold: 3
                  error_threshold: 50%
                  reset_timeout: 30s
            "#,
        )
        .with_subgraphs_url(upstream.url())
        .build()
        .start()
        .await;
    let oversized = upstream
        .mock("GET", "/plain/oversized")
        .with_status(200)
        .with_body("x")
        .expect(5)
        .create_async()
        .await;
    let empty = upstream
        .mock("GET", "/plain/empty")
        .with_status(204)
        .create_async()
        .await;
    for _ in 0..5 {
        let response = router
            .send_graphql_request(r#"{ plain(id:"oversized") }"#, None, None)
            .await
            .string_body()
            .await;
        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(
            response["errors"][0]["extensions"]["code"], "CONNECTOR_RESPONSE_SIZE_LIMIT_EXCEEDED",
            "{response}"
        );
    }
    let response = router
        .send_graphql_request(r#"{ plain(id:"empty") }"#, None, None)
        .await;
    insta::assert_snapshot!(response.json_body_string_pretty().await, @r#"
    {
      "data": {
        "plain": null
      }
    }
    "#);
    oversized.assert_async().await;
    empty.assert_async().await;
    let scrape = router
        .serv()
        .get("/metrics")
        .send()
        .await
        .unwrap()
        .string_body()
        .await;
    let rejected = scrape
        .lines()
        .find(|line| {
            line.starts_with("http_client_request_duration_seconds_count{")
                && line.contains("http_response_status_code=\"200\"")
        })
        .expect("request count for capped 200 responses");
    assert!(
        rejected.contains("error_type=\"response_size_limit\""),
        "{rejected}"
    );
    assert!(!rejected.contains("graphql_response_status"), "{rejected}");
    assert!(rejected.ends_with(" 5"), "{rejected}");
}

#[ntex::test]
async fn should_count_oversized_responses_with_configured_failure_status() {
    let mut upstream = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false

            limits:
              connector:
                all: { http_max_response_size: 0B }
            telemetry:
              metrics:
                exporters: [{ kind: prometheus, path: /metrics }]
            traffic_shaping:
              all:
                circuit_breaker:
                  enabled: true
                  volume_threshold: 3
                  error_threshold: 50%
                  reset_timeout: 1h
                  error_status_codes: ["50x"]
            "#,
        )
        .with_subgraphs_url(upstream.url())
        .build()
        .start()
        .await;
    let oversized = upstream
        .mock("GET", "/plain/oversized")
        .with_status(503)
        .with_body("x")
        .expect(4)
        .create_async()
        .await;
    for expected in ["CONNECTOR_RESPONSE_SIZE_LIMIT_EXCEEDED"; 4]
        .into_iter()
        .chain(["REQUEST_CIRCUIT_BREAKER_OPEN"])
    {
        let response = router
            .send_graphql_request(r#"{ plain(id:"oversized") }"#, None, None)
            .await
            .string_body()
            .await;
        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(
            response["errors"][0]["extensions"]["code"], expected,
            "{response}"
        );
    }
    oversized.assert_async().await;
    let scrape = router
        .serv()
        .get("/metrics")
        .send()
        .await
        .unwrap()
        .string_body()
        .await;
    for (metric, value) in [
        ("hive_router_circuit_breaker_failures_total", "4"),
        ("hive_router_circuit_breaker_short_circuits_total", "1"),
    ] {
        let line = scrape
            .lines()
            .find(|line| line.starts_with(&format!("{metric}{{")))
            .unwrap_or_else(|| panic!("missing {metric} in {scrape}"));
        assert!(line.contains("subgraph_name=\"warehouse\""), "{line}");
        assert!(line.ends_with(&format!(" {value}")), "{line}");
    }
    // independent connector breakers share the original name, so they don't report its state
    assert!(
        !scrape
            .lines()
            .any(|line| line.starts_with("hive_router_circuit_breaker_state")),
        "{scrape}"
    );
}

#[ntex::test]
async fn should_resolve_request_timeout_only_for_http() {
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false

            traffic_shaping:
              all:
                request_timeout:
                  expression: '.request.headers."x-upstream-timeout"'
            "#,
        )
        .with_subgraphs_url("http://127.0.0.1:1".to_owned())
        .build()
        .start()
        .await;
    let http = router
        .send_graphql_request(r#"{ plain(id: "timeout") }"#, None, None)
        .await
        .string_body()
        .await;
    let http: Value = serde_json::from_str(&http).unwrap();
    assert_eq!(
        http["errors"][0]["extensions"]["code"], "SUBGRAPH_TIMEOUT_EXPRESSION_RESOLUTION_FAILURE",
        "{http}"
    );
    assert!(
        http["errors"][0]["message"]
            .as_str()
            .unwrap()
            .contains("Invalid duration type: null"),
        "{http}"
    );
    assert_eq!(
        http["errors"][0]["extensions"]["service"], "warehouse",
        "{http}"
    );
    let virtual_response = router
        .send_graphql_request(r#"{ local(value: "virtual") }"#, None, None)
        .await;
    insta::assert_snapshot!(virtual_response.json_body_string_pretty().await, @r#"
    {
      "data": {
        "local": "virtual"
      }
    }
    "#);
}

#[ntex::test]
async fn should_apply_source_timeout_to_the_body() {
    let mut server = mockito::Server::new_async().await;
    let router = TestRouter::builder()
        .capture_logs()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false
            log: { format: json, filter: 'info,router::http_client=debug' }
            traffic_shaping:
              all: { request_timeout: 30s }
              connector:
                sources:
                  warehouse.warehouse:
                    request_timeout:
                      expression: 'if .request.operation.type == "query" { "500ms" } else { .default }'
            "#,
        )
        .with_subgraphs_url(server.url())
        .build()
        .start()
        .await;
    let gate = Gate::default();
    let wait = gate.waiter();
    let stalled = server
        .mock(
            "GET",
            "/v1/catalog/stock/default/default?scope=base&scope=source&scope=connector",
        )
        .with_chunked_body(move |writer| {
            writer.write_all(b"[")?;
            wait("stock");
            writer.write_all(b"]")
        })
        .create_async()
        .await;
    let wait = gate.waiter();
    let source_default = server
        .mock("POST", "/v1/catalog/update?scope=base&scope=source")
        .with_chunked_body(move |writer| {
            wait("update");
            writer.write_all(br#""updated""#)
        })
        .create_async()
        .await;
    // the mutation is held until the query timed out, so it outlives the query timeout
    let (mutation, _) = tokio::time::timeout(
        Duration::from_secs(10),
        futures::future::join(
            async {
                router
                    .send_graphql_request(r#"mutation { update(id:"1") }"#, None, None)
                    .await
                    .json_body_string_pretty()
                    .await
            },
            async {
                assert_eq!(gate.arrivals(1).await, ["update"]);
                let response = router
                    .send_graphql_request("{ stock { id } }", None, None)
                    .await
                    .string_body()
                    .await;
                let response: Value = serde_json::from_str(&response).unwrap();
                assert_eq!(
                    response["errors"][0]["extensions"]["code"], "GATEWAY_TIMEOUT",
                    "{response}"
                );
                drop(gate);
            },
        ),
    )
    .await
    .expect("connector requests did not finish");
    insta::assert_snapshot!(mutation, @r#"
    {
      "data": {
        "update": "updated"
      }
    }
    "#);
    let logs = router.logs();
    let timeout = logs
        .by_message("connector request failed")
        .expect("connector timeout log");
    assert_eq!(timeout["failure"], "Timeout");
    assert_eq!(timeout["reason"], "response_body_timeout");
    assert_eq!(timeout["http_status"], 200);
    stalled.assert_async().await;
    source_default.assert_async().await;
}

#[ntex::test]
async fn should_sign_root_and_batched_connector_requests() {
    let upstream = TestSubgraphs::builder()
        .with_on_request(|request| {
            let body = match request.path.as_str() {
                "/parcels" => r#"[{"code":"1","depot":{"region":"east"}}]"#,
                "/tracking" => r#"[{"code":"1","depot":{"region":"east"},"location":"warehouse"}]"#,
                _ => return None,
            };
            Some(ResponseLike::new(
                http::StatusCode::OK,
                Some(body.into()),
                None,
            ))
        })
        .build()
        .start()
        .await;
    let endpoint = upstream.url();
    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/batch/supergraph.graphql
            connectors:
              sources:
                parcels.parcels:
                  override_url: {endpoint}
                  aws_sig_v4:
                    region: us-east-1
                    service_name: dynamodb
                    credentials:
                      type: static
                      access_key_id: localstack-key_1
                      secret_access_key: example-key
                      session_token: example-token
            headers:
              connector:
                sources:
                  parcels.parcels:
                    request: [{{ insert: {{ name: x-amz-target, value: ExampleOperation }} }}]
            "#,
        ))
        .build()
        .start()
        .await;
    let response = router
        .send_graphql_request("{ parcels { location } }", None, None)
        .await
        .string_body()
        .await;
    assert_eq!(
        serde_json::from_str::<Value>(&response).unwrap(),
        json!({"data":{"parcels":[{"location":"warehouse"}]}})
    );
    let requests: Vec<_> = upstream
        .requests_log()
        .into_iter()
        .flat_map(|(_, requests)| requests)
        .collect();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        let headers = &request.headers;
        let authorization = headers["authorization"].to_str().unwrap();
        assert!(authorization.starts_with("AWS4-HMAC-SHA256 Credential=localstack-key_1/"));
        assert!(authorization.contains("/us-east-1/dynamodb/aws4_request, SignedHeaders="));
        assert!(authorization.contains("x-amz-date;x-amz-security-token;x-amz-target,"));
        assert_eq!(headers["x-amz-security-token"], "example-token");
    }
    let tracking = requests
        .iter()
        .find(|request| request.path == "/tracking")
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(tracking.body.as_ref().unwrap()).unwrap(),
        json!({"keys":[{"code":"1","depot":{"region":"east"}}]})
    );
    assert!(tracking.headers["authorization"]
        .to_str()
        .unwrap()
        .contains("content-type;"));
}

#[ntex::test]
async fn should_keep_client_identity_scoped_to_its_tls_source() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let ca = generate_keypair().await;
    let client = generate_keypair().await;
    let mut client_roots = RootCertStore::empty();
    client_roots
        .add(CertificateDer::from_pem_file(&client.cert_file_path).unwrap())
        .unwrap();
    let config = ServerConfig::builder()
        .with_client_cert_verifier(
            WebPkiClientVerifier::builder(client_roots.into())
                .build()
                .unwrap(),
        )
        .with_single_cert(
            vec![CertificateDer::from_pem_file(&ca.cert_file_path).unwrap()],
            PrivateKeyDer::from_pem_file(&ca.key_file_path).unwrap(),
        )
        .unwrap();
    let upstream = TestSubgraphs::builder()
        .with_rustls_config(RustlsConfig::from_config(Arc::new(config)))
        .with_on_request(|_| {
            Some(ResponseLike::new(
                http::StatusCode::OK,
                Some(r#"[{"id":"tls"}]"#.into()),
                None,
            ))
        })
        .build()
        .start()
        .await;
    let ca_path = ca.cert_file_path;
    let client_cert = client.cert_file_path;
    let client_key = client.key_file_path;
    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false
            traffic_shaping:
              connector:
                sources:
                  warehouse.warehouse:
                    tls:
                      cert_file: "{ca_path}"
                      client_auth:
                        cert_file: "{client_cert}"
                        key_file: "{client_key}"
                  warehouse.anonymous:
                    tls:
                      cert_file: "{ca_path}"
            "#,
        ))
        .with_subgraphs(&upstream)
        .build()
        .start()
        .await;
    let response = router
        .send_graphql_request("{ stock { id } anonymous }", None, None)
        .await
        .string_body()
        .await;
    let response: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(
        response["data"],
        json!({"stock":[{"id":"tls"}], "anonymous":null}),
        "{response}"
    );
    assert_eq!(
        response["errors"][0]["extensions"]["code"],
        "HTTP_CLIENT_ERROR"
    );
}
