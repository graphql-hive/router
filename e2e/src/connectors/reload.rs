use std::{fs, path::Path, time::Duration};

use serde_json::Value;

use crate::testkit::{
    supergraph_temp_file_with_subgraphs, ClientResponseExt, Gate, TestRouter,
    DEFAULT_SUBGRAPH_ORIGIN,
};

// one rename with a newer mtime, so a poll never reads half the sdl or skips an equal mtime
fn replace_supergraph(path: &Path, sdl: String) {
    let modified = fs::metadata(path).unwrap().modified().unwrap() + Duration::from_secs(1);
    let replacement = tempfile::NamedTempFile::new_in(path.parent().unwrap()).unwrap();
    fs::write(replacement.path(), sdl).unwrap();
    replacement.as_file().set_modified(modified).unwrap();
    replacement.persist(path).unwrap();
}

#[ntex::test]
async fn should_warn_only_once_per_ignored_setting_and_name() {
    let supergraph = tempfile::NamedTempFile::with_suffix(".graphql").unwrap();
    let sdl = include_str!(
        "../../../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql"
    );
    let computed = sdl.replace(
        "$request.headers.'x-input'",
        "$request.headers->get($('x-input'))",
    );
    assert_ne!(computed, sdl);
    fs::write(supergraph.path(), computed).unwrap();
    let router = TestRouter::builder()
        .capture_logs()
        .inline_config(format!(
            r#"
                supergraph:
                  source: file
                  path: {}
                log: {{ format: json }}
                connectors:
                  sources:
                    warehouse.dormant: {{}}
                headers:
                  subgraphs:
                    warehouse: {{}}
                traffic_shaping:
                  subgraphs:
                    warehouse_Query_plain_0: {{}}
                demand_control:
                  enabled: true
                  operation_cost: {{ max: 1000, mode: enforce }}
                  default_list_size:
                    subgraphs: {{ warehouse: 2 }}
                  subgraphs_budget:
                    mode: enforce
                    subgraphs: {{ warehouse: 1 }}
                error_masking:
                  subgraphs: {{ warehouse: {{ enabled: false }} }}
                "#,
            supergraph.path().display()
        ))
        .with_subgraphs_url("http://127.0.0.1:1".to_owned())
        .build()
        .start()
        .await;
    let logs = router.logs().lines_json;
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
                    && ["subgraph", "source_key"]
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
    let computed = logs
        .iter()
        .filter(|log| {
            log.get("message").is_some_and(|message| {
                message == "connector mapping reads headers with a computed key"
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(computed.len(), 1, "{computed:?}");
    assert_eq!(computed[0]["subgraph"], "warehouse");
    assert_eq!(computed[0]["coordinate"], "warehouse:Query.sourceInputs[0]");
    assert_eq!(computed[0]["headers"], "request");
}

#[ntex::test]
async fn should_reject_invalid_source_settings_on_reload_and_keep_serving() {
    let mut upstream = mockito::Server::new_async().await;
    let file = supergraph_temp_file_with_subgraphs(
        "../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql",
        &upstream.url(),
        &[DEFAULT_SUBGRAPH_ORIGIN],
    );
    let original = fs::read_to_string(&file).unwrap();
    let invalid_pem = tempfile::NamedTempFile::new().unwrap();
    let old_request = upstream
        .mock("GET", "/v1/catalog/inputs/old?scope=base&scope=source")
        .with_body("{}")
        .expect(3)
        .create_async()
        .await;
    let router = TestRouter::builder()
        .capture_logs()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: {}
              poll_interval: 100ms
            log: {{ format: json }}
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
    tokio::time::timeout(Duration::from_secs(10), async {
        for (source, expected) in [
            (
                "bad_tls",
                "Failed to build Apollo Connectors for 'warehouse.bad_tls': could not build TLS client: Unexpected invalid certificates",
            ),
            (
                "bad_timeout",
                "timeout for subgraph 'warehouse.bad_timeout'. Please check your VRL expression for syntax errors. Diagnostic: \\nerror[E204]: syntax error",
            ),
            ("bad_header", "connector insertion destination is reserved"),
        ] {
            let updated = original
                .replace(
                    "args: {name: \"warehouse\", http:",
                    &format!("args: {{name: \"{source}\", http:"),
                )
                .replace("source: \"warehouse\",", &format!("source: \"{source}\","));
            assert_ne!(updated, original);
            replace_supergraph(&file, updated);
            let failure = loop {
                let logs = router.logs();
                if let Some(i) = logs.lines.iter().position(|line| line.contains(expected)) {
                    break logs.lines_json[i].clone();
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            };
            assert_eq!(failure["target"], "router::supergraph");
            assert_eq!(
                failure["message"],
                "supergraph failed to build, keeping the previous one"
            );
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
    })
    .await
    .unwrap_or_else(|_| panic!("reloads did not fail: {:?}", router.logs().lines));
    let logs = router.logs();
    let activated = logs
        .lines_json
        .iter()
        .filter(|log| {
            log.get("message")
                .is_some_and(|message| message == "new supergraph activated")
        })
        .collect::<Vec<_>>();
    assert_eq!(activated.len(), 1, "{activated:?}");
    assert_eq!(activated[0]["target"], "router::supergraph");
    assert_eq!(activated[0]["connectors"], 12);
    assert_eq!(activated[0]["connector_sources"], 2);
    assert!(!router.logs().lines.join("\n").contains("private-marker"));
    old_request.assert_async().await;
}

#[ntex::test]
async fn should_rebind_source_options_on_reload_without_changing_in_flight_work() {
    let file = supergraph_temp_file_with_subgraphs(
        "../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql",
        "http://127.0.0.1:1",
        &[DEFAULT_SUBGRAPH_ORIGIN],
    );
    let mut old = mockito::Server::new_async().await;
    let mut new = mockito::Server::new_async().await;
    let old_url = old.url();
    let new_url = new.url();
    let gate = Gate::default();
    let wait = gate.waiter();
    let old_request = old
        .mock("GET", "/old/catalog/inputs/old?scope=source")
        .with_chunked_body(move |writer| {
            wait("old");
            writer.write_all(b"{}")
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
        gate.arrivals(1).await;
        let original = fs::read_to_string(&file).unwrap();
        let updated = original
            .replace(
                "args: {name: \"warehouse\", http:",
                "args: {name: \"archive\", http:",
            )
            .replace("source: \"warehouse\",", "source: \"archive\",")
            .replace("contextInput: String", "contextAfterReload: String");
        replace_supergraph(&file, updated);
        // probe schema publication without joining the held rest call
        while !router
            .send_graphql_request("{ contextAfterReload }", None, None)
            .await
            .status()
            .is_success()
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let response = router
            .send_graphql_request("{ sourceInputs }", None, None)
            .await
            .string_body()
            .await;
        let response: Value = serde_json::from_str(&response).unwrap();
        let value: Value =
            serde_json::from_str(response["data"]["sourceInputs"].as_str().unwrap()).unwrap();
        assert_eq!(value["enabled"], true);
        drop(gate);
    };
    // a failure drops the gate too, so the held request never outlives the test
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(inflight, reload)
    })
    .await
    .expect("reload did not finish");
    old_request.assert_async().await;
    new_request.assert_async().await;
}
