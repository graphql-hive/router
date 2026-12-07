use super::*;
use std::{io::Write, time::Duration};

#[ntex::test]
async fn connectors_bound_chunked_and_decoded_response_bodies() {
    let mut server = mockito::Server::new_async().await;
    let router = runtime(
        &server.url(),
        "limits:\n  connector:\n    all: { http_max_response_size: 64B }\n",
    )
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
        .json_body()
        .await;
    let response: Value = serde_json::from_str(&response.to_string()).unwrap();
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
async fn connectors_zero_byte_cap_allows_empty_bodies_without_tripping_the_breaker() {
    let mut upstream = mockito::Server::new_async().await;
    let router = runtime(
        &upstream.url(),
        r#"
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
            .json_body()
            .await;
        let response: Value = serde_json::from_str(&response.to_string()).unwrap();
        assert_eq!(
            response["errors"][0]["extensions"]["code"], "CONNECTOR_RESPONSE_SIZE_LIMIT_EXCEEDED",
            "{response}"
        );
    }
    let response = router
        .send_graphql_request(r#"{ plain(id:"empty") }"#, None, None)
        .await
        .json_body()
        .await;
    assert_eq!(response, sonic_rs::json!({"data": {"plain": null}}));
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
async fn connectors_count_oversized_responses_with_configured_failure_status() {
    let mut upstream = mockito::Server::new_async().await;
    let router = runtime(
        &upstream.url(),
        r#"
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
      error_status_codes: ["50x"]
"#,
    )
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
            .json_body()
            .await;
        let response: Value = serde_json::from_str(&response.to_string()).unwrap();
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
async fn connectors_resolve_request_timeout_only_for_http() {
    let router = runtime(
        "http://127.0.0.1:1",
        r#"
traffic_shaping:
  all:
    request_timeout:
      expression: '.request.headers."x-upstream-timeout"'
"#,
    )
    .await;
    let http = router
        .send_graphql_request(r#"{ plain(id: "timeout") }"#, None, None)
        .await
        .json_body()
        .await;
    let http: Value = serde_json::from_str(&http.to_string()).unwrap();
    assert_eq!(
        http["errors"][0]["message"],
        "Apollo Connectors: Could not resolve connector request timeout",
        "{http}"
    );
    let virtual_response = router
        .send_graphql_request(r#"{ local(value: "virtual") }"#, None, None)
        .await
        .json_body()
        .await;
    assert_eq!(
        virtual_response,
        sonic_rs::json!({"data": {"local": "virtual"}})
    );
}

#[ntex::test]
async fn connectors_apply_source_timeout_to_the_body() {
    let mut server = mockito::Server::new_async().await;
    let router = runtime(
        &server.url(),
        r#"
traffic_shaping:
  all: { request_timeout: 2s }
  connector:
    sources:
      warehouse.warehouse:
        request_timeout:
          expression: 'if .request.operation.type == "query" { "50ms" } else { .default }'
"#,
    )
    .await;
    let stalled = server
        .mock(
            "GET",
            "/v1/catalog/stock/default/default?scope=base&scope=source&scope=connector",
        )
        .with_chunked_body(|writer| {
            writer.write_all(b"[")?;
            std::thread::sleep(Duration::from_millis(200));
            writer.write_all(b"]")
        })
        .create_async()
        .await;
    let source_default = server
        .mock("POST", "/v1/catalog/update?scope=base&scope=source")
        .with_chunked_body(|writer| {
            std::thread::sleep(Duration::from_millis(200));
            writer.write_all(br#""updated""#)
        })
        .create_async()
        .await;
    let response = router
        .send_graphql_request("{ stock { id } }", None, None)
        .await
        .json_body()
        .await;
    let response: Value = serde_json::from_str(&response.to_string()).unwrap();
    assert_eq!(
        response["errors"][0]["extensions"]["code"], "GATEWAY_TIMEOUT",
        "{response}"
    );
    let response = router
        .send_graphql_request(r#"mutation { update(id:"1") }"#, None, None)
        .await
        .json_body()
        .await;
    assert_eq!(response, sonic_rs::json!({"data": {"update":"updated"}}));
    stalled.assert_async().await;
    source_default.assert_async().await;
}

#[ntex::test]
async fn connectors_keep_client_identity_scoped_to_its_tls_source() {
    use crate::testkit::{generate_keypair, ResponseLike};
    use axum_server::tls_rustls::RustlsConfig;
    use rustls::{
        pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
        server::WebPkiClientVerifier,
        RootCertStore, ServerConfig,
    };
    use std::sync::Arc;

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
    let router = runtime(
        &upstream.url(),
        &format!(
            r#"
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
            ca_path = ca.cert_file_path,
            client_cert = client.cert_file_path,
            client_key = client.key_file_path
        ),
    )
    .await;
    let response = router
        .send_graphql_request("{ stock { id } anonymous }", None, None)
        .await
        .json_body()
        .await;
    let response: Value = serde_json::from_str(&response.to_string()).unwrap();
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
