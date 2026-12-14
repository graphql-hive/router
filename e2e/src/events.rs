use std::{collections::HashMap, time::Duration};

use futures::StreamExt;
use hive_router::executor::executors::{
    graphql_transport_ws::SubscribePayload, websocket_client::WsClient,
};
use serde_json::json;
use tokio::time::timeout;

use crate::testkit::{coprocessor::TestCoprocessor, TestRouter};

const CONFIG: &str = r#"
supergraph:
  source: file
  path: ../bin/router/src/query_planner/tests/fixtures/events/supergraph.graphql
subscriptions:
  enabled: true
websocket:
  enabled: true
event_providers:
  bus: { kind: memory }
error_masking:
  all: { enabled: false }
"#;

#[ntex::test]
async fn maps_events_from_argument_and_context_channels_and_fetches_main_only_fields() {
    let mut main = mockito::Server::new_async().await;
    let entities = main
        .mock("POST", "/")
        .match_request(|request| {
            let body: serde_json::Value = serde_json::from_slice(request.body().unwrap()).unwrap();
            let query = body["query"].as_str().unwrap();
            query.contains("_entities")
                && query.contains("name")
                && !query.contains("price")
                && body["variables"]["representations"] == json!([{"__typename":"Quote", "id":"7"}])
        })
        .with_header("content-type", "application/json")
        .with_body(json!({"data":{"_entities":[{"name":"Example"}]}}).to_string())
        .expect(2)
        .create_async()
        .await;
    let mut coprocessor = TestCoprocessor::new().await;
    let patch = coprocessor
        .mock_stage("graphql.request")
        .with_header("content-type", "application/json")
        .with_body(
            json!({"version":1,"control":"continue","context":{"userId":"alice"}}).to_string(),
        )
        .expect(1)
        .create();
    let router = TestRouter::builder()
        .inline_config(format!(
            r#"{CONFIG}
coprocessor:
  url: http://{}/coprocessor
  protocol: http1
  stages:
    graphql:
      request:
        include: {{ headers: true }}
"#,
            coprocessor.host_with_port()
        ))
        .with_subgraphs_url(main.url())
        .with_subgraph_origins(&["http://main"])
        .build()
        .start()
        .await;
    let runtime = router.schema_state().configured_runtime().unwrap();
    let bus = &runtime.subgraph_executor_map;
    let mut client = WsClient::new(router.ws().await).init(None).await.unwrap();
    let mut stream = client.subscribe(SubscribePayload {
        query: "subscription Watch($id: ID!) { tick: quote(instrumentId: $id) { id price name } }".into(),
        variables: Some(HashMap::from([("id".into(), sonic_rs::json!(7))])),
        ..Default::default()
    }, None).await.unwrap();

    timeout(Duration::from_secs(5), async {
        // graphql-ws doesn't acknowledge individual subscriptions
        while !bus.publish_event("bus", "quote:7", vec![0xc1].into()) {
            tokio::select! {
                response = stream.next() => panic!("unexpected response: {response:?}"),
                _ = tokio::task::yield_now() => {}
            }
        }
        assert!(bus.publish_event(
            "bus",
            "quote:7",
            rmp_serde::to_vec_named(&json!({"wrong":true}))
                .unwrap()
                .into()
        ));
        for (channel, payload, price) in [
            ("quote:7", json!({"id":7,"price":"4.20"}), json!("4.20")),
            ("user:alice", json!({"id":7}), json!(null)),
        ] {
            let bytes = rmp_serde::to_vec_named(&json!({"payload":payload})).unwrap();
            assert!(bus.publish_event("bus", channel, bytes.into()));
            let response = stream.next().await.unwrap().unwrap();
            assert!(response.errors.is_none(), "{:?}", response.errors);
            assert_eq!(
                serde_json::to_value(response.data).unwrap(),
                json!({"tick":{"id":"7","price":price,"name":"Example"}})
            );
        }
    })
    .await
    .unwrap();
    patch.assert_async().await;
    entities.assert_async().await;
}

#[ntex::test]
async fn reports_no_channels_and_completes_the_subscription() {
    let router = TestRouter::builder()
        .inline_config(CONFIG)
        .build()
        .start()
        .await;
    let mut client = WsClient::new(router.ws().await).init(None).await.unwrap();
    let mut stream = client
        .subscribe(
            SubscribePayload {
                query: "subscription { updates { id } }".into(),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    timeout(Duration::from_secs(5), async {
        let response = stream.next().await.unwrap().unwrap();
        let errors = response.errors.unwrap();
        assert_eq!(
            errors[0].extensions.code.as_deref(),
            Some("EVENT_SUBSCRIPTION_NO_CHANNELS")
        );
        assert_eq!(errors[0].extensions.service_name.as_deref(), Some("events"));
        assert!(stream.next().await.is_none());
    })
    .await
    .unwrap();
}
