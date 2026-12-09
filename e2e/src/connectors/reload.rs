use std::{
    fs,
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::Value;

use crate::testkit::{
    stdout::CaptureStdoutExt, supergraph_temp_file_with_subgraphs, ClientResponseExt, TestRouter,
};

#[ntex::test]
async fn should_warn_only_once_per_ignored_setting_and_name() {
    let (logs, _router) = async {
        TestRouter::builder()
            .inline_config(
                r#"
                supergraph:
                  source: file
                  path: src/connectors/runtime.graphql
                log: { format: json }
                connectors:
                  sources:
                    warehouse.dormant: {}
                headers:
                  subgraphs:
                    warehouse: {}
                traffic_shaping:
                  subgraphs:
                    warehouse_Query_plain_0: {}
                demand_control:
                  enabled: true
                  operation_cost: { max: 1000, mode: enforce }
                  default_list_size:
                    subgraphs: { warehouse: 2 }
                  subgraphs_budget:
                    mode: enforce
                    subgraphs: { warehouse: 1 }
                error_masking:
                  subgraphs: { warehouse: { enabled: false } }
                "#,
            )
            .with_subgraphs_url("http://127.0.0.1:1".to_owned())
            .build()
            .start()
            .await
    }
    .capture_stdout_json_and_result()
    .await;
    let logs = logs.lines_json;
    for (section, name) in [
        ("connectors.sources", "warehouse.dormant"),
        ("headers.subgraphs", "warehouse"),
        ("traffic_shaping.subgraphs", "warehouse_Query_plain_0"),
        ("demand_control.default_list_size.subgraphs", "warehouse"),
        ("demand_control.subgraphs_budget.subgraphs", "warehouse"),
    ] {
        let matching = logs
            .iter()
            .filter(|log| {
                log.get("setting").is_some_and(|value| value == section)
                    && ["subgraph", "source"]
                        .iter()
                        .any(|key| log.get(*key).is_some_and(|value| value == name))
            })
            .collect::<Vec<_>>();
        assert_eq!(matching.len(), 1, "{section}: {matching:?}");
        assert!(!matching[0]["message"]
            .as_str()
            .unwrap()
            .contains("refers to a subgraph absent"));
        if section.starts_with("demand_control.") {
            assert_eq!(
                matching[0]["message"],
                "demand control configuration does not apply to connector fetches"
            );
        }
    }
    assert!(!logs.iter().any(|log| log
        .get("setting")
        .is_some_and(|setting| setting == "error_masking.subgraphs")));
}

#[ntex::test]
async fn should_reject_invalid_source_settings_on_reload_and_keep_serving() {
    let mut upstream = mockito::Server::new_async().await;
    let file =
        supergraph_temp_file_with_subgraphs("src/connectors/runtime.graphql", &upstream.url());
    let original = fs::read_to_string(&file).unwrap();
    let invalid_pem = tempfile::NamedTempFile::new().unwrap();
    let old_request = upstream
        .mock("GET", "/v1/catalog/inputs/old?scope=base&scope=source")
        .with_body("{}")
        .expect(3)
        .create_async()
        .await;
    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: {}
              poll_interval: 100ms
            log: {{ format: json }}
            telemetry:
              metrics:
                exporters: [{{ kind: prometheus, path: /metrics }}]
            connectors:
              sources:
                warehouse.warehouse:
                  "$config": {{ version: old, enabled: true }}
            traffic_shaping:
              connector:
                sources:
                  warehouse.bad_tls:
                    tls: {{ cert_file: '{}' }}
                  warehouse.bad_timeout:
                    request_timeout: {{ expression: 'if {{' }}
            headers:
              connector:
                sources:
                  warehouse.bad_header:
                    request:
                      - insert: {{ name: accept-encoding, value: private-marker }}
            "#,
            file.display(),
            invalid_pem.path().display(),
        ))
        .build()
        .start()
        .await;
    let (logs, result) = async {
        for (index, source) in ["bad_tls", "bad_timeout", "bad_header"]
            .into_iter()
            .enumerate()
        {
            let updated = original
                .replace(
                    "args: {name: \"warehouse\", http:",
                    &format!("args: {{name: \"{source}\", http:"),
                )
                .replace("source: \"warehouse\",", &format!("source: \"{source}\","));
            assert_ne!(updated, original);
            let replacement = tempfile::NamedTempFile::new_in(file.parent().unwrap()).unwrap();
            fs::write(replacement.path(), updated).unwrap();
            replacement.persist(&file).unwrap();
            let count = format!(" {}", index + 1);
            let mut process_metrics = Vec::new();
            if tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    let scrape = router
                        .serv()
                        .get("/metrics")
                        .send()
                        .await
                        .unwrap()
                        .string_body()
                        .await;
                    process_metrics = scrape
                        .lines()
                        .filter(|line| line.starts_with("hive_router_supergraph_process_duration"))
                        .map(str::to_owned)
                        .collect();
                    if process_metrics.iter().any(|line| {
                        line.starts_with("hive_router_supergraph_process_duration_seconds_count{")
                            && line.contains("status=\"error\"")
                            && line.ends_with(&count)
                    }) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .is_err()
            {
                return Err(format!(
                    "reload for {source} did not fail: {process_metrics:?}"
                ));
            }
            let response = router
                .send_graphql_request("{ sourceInputs }", None, None)
                .await
                .string_body()
                .await;
            let response: Value = serde_json::from_str(&response).unwrap();
            let value: Value =
                serde_json::from_str(response["data"]["sourceInputs"].as_str().unwrap()).unwrap();
            assert_eq!(value["enabled"], true, "{response}");
        }
        Ok(())
    }
    .capture_stdout_json_and_result()
    .await;
    assert!(
        result.is_ok(),
        "{result:?}: {:?}",
        logs.by_message("Supergraph updated successfully")
    );
    let logs = logs.lines.join("\n");
    for expected in [
        "Could not build TLS client for connector source warehouse.bad_tls",
        "Invalid request timeout for connector source warehouse.bad_timeout",
        "connector insertion destination is reserved",
    ] {
        assert!(logs.contains(expected), "missing {expected}: {logs}");
    }
    assert!(!logs.contains("private-marker"));
    old_request.assert_async().await;
}

#[ntex::test]
async fn should_rebind_source_options_on_reload_without_changing_in_flight_work() {
    let file =
        supergraph_temp_file_with_subgraphs("src/connectors/runtime.graphql", "http://127.0.0.1:1");
    let mut old = mockito::Server::new_async().await;
    let mut new = mockito::Server::new_async().await;
    let old_url = old.url();
    let new_url = new.url();
    let old_started = Arc::new(tokio::sync::Notify::new());
    let (release, released) = std::sync::mpsc::channel();
    let released = Arc::new(Mutex::new(released));
    let old_request = old
        .mock("GET", "/old/catalog/inputs/old?scope=source")
        .with_chunked_body({
            let old_started = old_started.clone();
            move |writer| {
                old_started.notify_one();
                released
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(15))
                    .unwrap();
                writer.write_all(b"{}")
            }
        })
        .create_async()
        .await;
    let new_request = new
        .mock("GET", "/new/catalog/inputs/new?scope=source")
        .with_body("{}")
        .create_async()
        .await;
    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: {}
              poll_interval: 100ms
            connectors:
              sources:
                warehouse.warehouse:
                  override_url: {old_url}/old
                  "$config": {{ version: old, enabled: false }}
                warehouse.archive:
                  override_url: {new_url}/new
                  "$config": {{ version: new, enabled: true }}
            "#,
            file.display()
        ))
        .build()
        .start()
        .await;
    let inflight = async {
        let response = router
            .send_graphql_request("{ old: sourceInputs }", None, None)
            .await
            .string_body()
            .await;
        let response: Value = serde_json::from_str(&response).unwrap();
        let value: Value = serde_json::from_str(response["data"]["old"].as_str().unwrap()).unwrap();
        assert_eq!(value["enabled"], false);
    };
    let reload = async {
        tokio::time::timeout(Duration::from_secs(5), old_started.notified())
            .await
            .unwrap();
        let original = fs::read_to_string(&file).unwrap();
        let updated = original
            .replace(
                "args: {name: \"warehouse\", http:",
                "args: {name: \"archive\", http:",
            )
            .replace("source: \"warehouse\",", "source: \"archive\",")
            .replace("contextInput: String", "contextAfterReload: String");
        fs::write(&file, updated).unwrap();
        // probe schema publication without joining the held rest call
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let response = router
                    .send_graphql_request("{ contextAfterReload }", None, None)
                    .await;
                if response.status().is_success() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        let response = router
            .send_graphql_request("{ sourceInputs }", None, None)
            .await
            .string_body()
            .await;
        let response: Value = serde_json::from_str(&response).unwrap();
        let value: Value =
            serde_json::from_str(response["data"]["sourceInputs"].as_str().unwrap()).unwrap();
        assert_eq!(value["enabled"], true);
        release.send(()).unwrap();
    };
    tokio::join!(inflight, reload);
    old_request.assert_async().await;
    new_request.assert_async().await;
}
