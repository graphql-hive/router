use std::{collections::HashMap, time::Duration};

use futures::StreamExt;
use hive_router::executor::executors::{
    graphql_transport_ws::{ConnectionInitPayload, SubscribePayload},
    websocket_client::WsClient,
};
use hive_router::executor::response::subgraph_response::SubgraphResponse;
use serde_json::{json, Value};
use sonic_rs::JsonValueTrait;
use tokio::time::timeout;

use crate::testkit::{coprocessor::TestCoprocessor, Gate, Started, TestRouter};

const CONFIG: &str = r#"
supergraph:
  source: file
  path: ../bin/router/src/query_planner/tests/fixtures/events/supergraph.graphql
log: { format: json, filter: 'info,router::executor=debug' }
subscriptions:
  enabled: true
websocket:
  enabled: true
event_providers:
  bus: { kind: memory }
error_masking:
  all: { enabled: false }
"#;

async fn wait_for_subscriptions(router: &TestRouter<Started>, count: usize) {
    timeout(Duration::from_secs(5), async {
        while router
            .logs()
            .lines_json
            .iter()
            .filter(|log| {
                log.get("message")
                    .is_some_and(|msg| msg == "subscribed to event channels")
            })
            .count()
            < count
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("subscription not ready: {:?}", router.logs().lines));
}

fn payload(response: SubgraphResponse<'_>) -> Value {
    serde_json::from_slice(response.bytes.as_deref().unwrap()).unwrap()
}

#[ntex::test]
async fn should_map_events_from_argument_and_context_channels_and_fetch_main_only_fields() {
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
        .capture_logs()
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

    // graphql-ws doesn't acknowledge individual subscriptions
    wait_for_subscriptions(&router, 1).await;
    timeout(Duration::from_secs(5), async {
        assert!(bus.publish_event("bus", "quote:7", vec![0xc1].into()));
        assert!(bus.publish_event(
            "bus",
            "quote:7",
            rmp_serde::to_vec_named(&json!({"wrong":true}))
                .unwrap()
                .into()
        ));
        let mut responses = Vec::new();
        for (channel, event) in [
            ("quote:7", json!({"id":7,"price":"4.20"})),
            ("user:alice", json!({"id":7})),
        ] {
            let bytes = rmp_serde::to_vec_named(&json!({"payload":event})).unwrap();
            assert!(bus.publish_event("bus", channel, bytes.into()));
            responses.push(payload(stream.next().await.unwrap().unwrap()));
        }
        insta::assert_json_snapshot!(responses, @r#"
        [
          {
            "data": {
              "tick": {
                "id": "7",
                "price": "4.20",
                "name": "Example"
              }
            }
          },
          {
            "data": {
              "tick": {
                "id": "7",
                "price": null,
                "name": "Example"
              }
            }
          }
        ]
        "#);
    })
    .await
    .unwrap();
    patch.assert_async().await;
    entities.assert_async().await;
}

#[ntex::test]
async fn should_not_share_an_event_subscription_across_analysis_contexts() {
    let mut coprocessor = TestCoprocessor::new().await;
    let patches = ["alice", "bob"].map(|user| {
        coprocessor
            .mock_stage_with_matcher("graphql.analysis", move |payload| {
                payload["headers"]
                    .get("authorization")
                    .is_some_and(|value| {
                        let token = format!("Bearer {user}");
                        value == &sonic_rs::json!([token]) || value == &sonic_rs::json!(token)
                    })
            })
            .with_header("content-type", "application/json")
            .with_body(
                json!({"version":1, "control":"continue", "context":{"userId":user}}).to_string(),
            )
            .expect(1)
            .create()
    });
    let router = TestRouter::builder()
        .capture_logs()
        .inline_config(format!(
            r#"{CONFIG}
traffic_shaping:
  router:
    dedupe: {{ enabled: true, headers: none }}
coprocessor:
  url: http://{}/coprocessor
  protocol: http1
  stages:
    graphql:
      analysis:
        include: {{ headers: true }}
"#,
            coprocessor.host_with_port()
        ))
        .build()
        .start()
        .await;
    let auth = |user: &str| {
        Some(ConnectionInitPayload::new(HashMap::from([(
            "authorization".to_string(),
            sonic_rs::json!(format!("Bearer {user}")),
        )])))
    };
    let mut alice = WsClient::new(router.ws().await)
        .init(auth("alice"))
        .await
        .unwrap();
    let mut bob = WsClient::new(router.ws().await)
        .init(auth("bob"))
        .await
        .unwrap();
    let request = || SubscribePayload {
        query: "subscription { ... on Subscription { tick: quote(instrumentId: 7) { id } } }"
            .into(),
        ..Default::default()
    };
    let mut first = alice.subscribe(request(), None).await.unwrap();
    wait_for_subscriptions(&router, 1).await;
    let mut second = bob.subscribe(request(), None).await.unwrap();
    wait_for_subscriptions(&router, 2).await;
    let runtime = router.schema_state().configured_runtime().unwrap();
    for user in ["alice", "bob"] {
        let bytes = rmp_serde::to_vec_named(&json!({"payload":{"id":user}})).unwrap();
        assert!(runtime.subgraph_executor_map.publish_event(
            "bus",
            &format!("user:{user}"),
            bytes.into()
        ));
    }
    let (first, second) = timeout(Duration::from_secs(5), async {
        tokio::join!(first.next(), second.next())
    })
    .await
    .unwrap();
    insta::assert_json_snapshot!([payload(first.unwrap().unwrap()), payload(second.unwrap().unwrap())], @r#"
    [
      {
        "data": {
          "tick": {
            "id": "alice"
          }
        }
      },
      {
        "data": {
          "tick": {
            "id": "bob"
          }
        }
      }
    ]
    "#);
    for patch in patches {
        patch.assert_async().await;
    }
}

#[ntex::test]
async fn should_end_with_one_provider_error_when_a_memory_subscriber_lags() {
    let mut main = mockito::Server::new_async().await;
    let gate = Gate::default();
    let wait = gate.waiter();
    let entities = main
        .mock("POST", "/")
        .with_header("content-type", "application/json")
        .with_chunked_body(move |writer| {
            wait("main");
            writer.write_all(br#"{"data":{"_entities":[{"name":"Example"}]}}"#)
        })
        .expect(1)
        .create_async()
        .await;
    let router = TestRouter::builder()
        .capture_logs()
        .inline_config(CONFIG)
        .with_subgraphs_url(main.url())
        .with_subgraph_origins(&["http://main"])
        .build()
        .start()
        .await;
    let runtime = router.schema_state().configured_runtime().unwrap();
    let mut client = WsClient::new(router.ws().await).init(None).await.unwrap();
    let mut stream = client
        .subscribe(
            SubscribePayload {
                query: "subscription { updates(ids: [7]) { id name } }".into(),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    wait_for_subscriptions(&router, 1).await;
    timeout(Duration::from_secs(5), async {
        let publish = || {
            assert!(runtime.subgraph_executor_map.publish_event(
                "bus",
                "quote:7",
                r#"{"id":7}"#.into()
            ))
        };
        publish();
        assert_eq!(gate.arrivals(1).await, ["main"]);
        // keep the first entity fetch in flight while overflowing the 128-message channel
        for _ in 0..129 {
            publish();
        }
        gate.release();
        let first = payload(stream.next().await.unwrap().unwrap());
        let error = payload(stream.next().await.unwrap().unwrap());
        insta::assert_json_snapshot!([first, error], @r#"
        [
          {
            "data": {
              "updates": {
                "id": "7",
                "name": "Example"
              }
            }
          },
          {
            "errors": [
              {
                "message": "Event provider failed: subscriber lagged",
                "extensions": {
                  "code": "EVENT_PROVIDER_ERROR",
                  "service": "events"
                }
              }
            ]
          }
        ]
        "#);
        assert!(stream.next().await.is_none());
    })
    .await
    .unwrap();
    entities.assert_async().await;
}

#[ntex::test]
async fn should_report_no_channels_and_complete_the_subscription() {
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
        insta::assert_json_snapshot!(payload(response), @r#"
        {
          "errors": [
            {
              "message": "No channels rendered for the event subscription",
              "extensions": {
                "code": "EVENT_SUBSCRIPTION_NO_CHANNELS",
                "service": "events"
              }
            }
          ]
        }
        "#);
        assert!(stream.next().await.is_none());
    })
    .await
    .unwrap();
}
