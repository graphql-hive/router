use super::*;
use std::{
    fs,
    sync::{Arc, Mutex},
    time::Duration,
};

#[ntex::test]
async fn connectors_warn_only_once_per_ignored_setting_and_name() {
    let (logs, _router) = async {
        runtime(
            "http://127.0.0.1:1",
            r#"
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
"#,
        )
        .await
    }
    .capture_stdout_json_and_result()
    .await;
    let logs = logs.lines_json;
    for (section, name) in [
        ("connectors.sources", "warehouse.dormant"),
        ("headers.subgraphs", "warehouse"),
        ("traffic_shaping.subgraphs", "warehouse_Query_plain_0"),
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
    }
}

#[ntex::test]
async fn connectors_rebind_source_options_on_reload_without_changing_in_flight_work() {
    let file = supergraph_temp_file_with_subgraphs(RUNTIME_FIXTURE, "http://127.0.0.1:1");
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
            .json_body()
            .await;
        let response: Value = serde_json::from_str(&response.to_string()).unwrap();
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
        // probe schema publication through a virtual field, so the held REST call is not joined.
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
            .json_body()
            .await;
        let response: Value = serde_json::from_str(&response.to_string()).unwrap();
        let value: Value =
            serde_json::from_str(response["data"]["sourceInputs"].as_str().unwrap()).unwrap();
        assert_eq!(value["enabled"], true);
        release.send(()).unwrap();
    };
    tokio::join!(inflight, reload);
    old_request.assert_async().await;
    new_request.assert_async().await;
}
