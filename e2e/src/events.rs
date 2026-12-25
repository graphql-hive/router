use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
    time::Duration,
};

use futures::StreamExt;
use hive_router::background_tasks::CancellationToken;
use hive_router::config::traffic_shaping::DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT;
use hive_router::executor::executors::{
    graphql_transport_ws::{ConnectionInitPayload, SubscribePayload},
    websocket_client::WsClient,
};
use hive_router::executor::response::subgraph_response::SubgraphResponse;
use hive_router::ntex::util::Bytes;
use hive_router::plugins::{
    event_provider::{
        BoxStream, EventMessage, EventProvider, EventProviderError, EventSubscription,
    },
    hooks::{
        on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
        on_subgraph_execute::{
            OnSubgraphExecuteStartHookPayload, OnSubgraphExecuteStartHookResult,
        },
    },
    plugin_trait::{RouterPlugin, StartHookPayload},
};
use serde_json::{json, Value};
use sonic_rs::JsonValueTrait;
use tokio::time::timeout;

use crate::testkit::{
    coprocessor::TestCoprocessor,
    event_provider::EventProviderHttpServerPlugin,
    websocket::{subscribe_expect_error, RawWebSocketClient},
    Gate, Started, TestRouter,
};

pub(crate) const CONFIG: &str = r#"
supergraph:
  source: file
  path: ../bin/router/src/query_planner/tests/fixtures/events/supergraph.graphql
subscriptions:
  enabled: true
  subgraph_buffer_capacity: 3
websocket:
  enabled: true
event_providers:
  bus: { kind: plugin, plugin: event_provider_http_server }
error_masking:
  all: { enabled: false }
plugins:
  event_provider_http_server: { enabled: true }
"#;

async fn publish(router: &TestRouter<Started>, channel: &str, message: Bytes) -> bool {
    let response = router
        .serv()
        .post(format!("/event-provider/bus/{channel}"))
        .send_body(message)
        .await
        .unwrap();
    match response.status() {
        http::StatusCode::ACCEPTED => true,
        http::StatusCode::NOT_FOUND => false,
        status => panic!("unexpected publish status: {status}"),
    }
}

pub(crate) async fn publish_when_ready(
    router: &TestRouter<Started>,
    channel: &str,
    message: Bytes,
) {
    timeout(Duration::from_secs(5), async {
        while !publish(router, channel, message.clone()).await {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("event subscription not ready");
}

fn payload(response: SubgraphResponse<'_>) -> Value {
    serde_json::from_slice(response.bytes.as_deref().unwrap()).unwrap()
}

#[derive(Default)]
struct RewriteChannel;

#[hive_router::async_trait]
impl RouterPlugin for RewriteChannel {
    type Config = ();

    fn plugin_name() -> &'static str {
        "rewrite_channel"
    }

    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        payload.initialize_plugin_with_defaults()
    }

    async fn on_subgraph_execute<'exec>(
        &'exec self,
        mut payload: OnSubgraphExecuteStartHookPayload<'exec>,
    ) -> OnSubgraphExecuteStartHookResult<'exec> {
        assert_eq!(payload.subgraph_name, "events");
        assert_eq!(payload.executor.executor_name(), "events");
        payload.execution_request.query = "subscription { updates(ids: [8]) { id } }";
        payload.proceed()
    }
}

#[ntex::test]
async fn subscription_plugin_hooks_can_change_the_event_channel() {
    let router = TestRouter::builder()
        .register_plugin::<EventProviderHttpServerPlugin>()
        .inline_config(format!("{CONFIG}  rewrite_channel: {{ enabled: true }}"))
        .register_plugin::<RewriteChannel>()
        .build()
        .start()
        .await;
    let mut client = WsClient::new(router.ws().await)
        .init(None, DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT)
        .await
        .unwrap();
    let mut stream = client
        .subscribe(
            SubscribePayload {
                query: "subscription { updates(ids: [7]) { id } }".into(),
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
    publish_when_ready(&router, "quote:8", Bytes::from_static(br#"{"id":8}"#)).await;
    let response = timeout(Duration::from_secs(5), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(payload(response), json!({"data":{"updates":{"id":"8"}}}));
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
        .register_plugin::<EventProviderHttpServerPlugin>()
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
    let mut client = WsClient::new(router.ws().await)
        .init(None, DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT)
        .await
        .unwrap();
    let mut stream = client.subscribe(SubscribePayload {
        query: "subscription Watch($id: ID!) { tick: quote(instrumentId: $id) { id price name } }".into(),
        variables: Some(HashMap::from([("id".into(), sonic_rs::json!(7))])),
        ..Default::default()
    }, None).await.unwrap();

    // graphql-ws doesn't acknowledge individual subscriptions
    publish_when_ready(&router, "quote:7", vec![0xc1].into()).await;
    timeout(Duration::from_secs(5), async {
        assert!(
            publish(
                &router,
                "quote:7",
                rmp_serde::to_vec_named(&json!({"wrong":true}))
                    .unwrap()
                    .into()
            )
            .await
        );
        let mut responses = Vec::new();
        for (channel, event) in [
            ("quote:7", json!({"id":7,"price":"4.20"})),
            ("user:alice", json!({"id":7})),
        ] {
            let bytes = rmp_serde::to_vec_named(&json!({"payload":event})).unwrap();
            assert!(publish(&router, channel, bytes.into()).await);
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
        .register_plugin::<EventProviderHttpServerPlugin>()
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
        .init(auth("alice"), DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT)
        .await
        .unwrap();
    let mut bob = WsClient::new(router.ws().await)
        .init(auth("bob"), DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT)
        .await
        .unwrap();
    let request = || SubscribePayload {
        query: "subscription { ... on Subscription { tick: quote(instrumentId: 7) { id } } }"
            .into(),
        ..Default::default()
    };
    let mut first = alice.subscribe(request(), None).await.unwrap();
    let mut second = bob.subscribe(request(), None).await.unwrap();
    for user in ["alice", "bob"] {
        let bytes = rmp_serde::to_vec_named(&json!({"payload":{"id":user}})).unwrap();
        publish_when_ready(&router, &format!("user:{user}"), bytes.into()).await;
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
async fn should_isolate_operation_contexts_on_one_websocket() {
    let mut coprocessor = TestCoprocessor::new().await;
    let publishes = coprocessor
        .mock_stage_with_matcher("router.request", |request| {
            request["path"]
                .as_str()
                .is_some_and(|path| path.starts_with("/event-provider/"))
        })
        .with_header("content-type", "application/json")
        .with_body(json!({"version":1,"control":"continue"}).to_string())
        .expect_at_least(1)
        .create();
    let upgrade = coprocessor
        .mock_stage_with_matcher("router.request", |request| {
            request["path"].as_str() == Some("/graphql")
        })
        .with_header("content-type", "application/json")
        .with_body(
            json!({"version":1,"control":"continue","context":{"tenant":"acme"}}).to_string(),
        )
        .expect(1)
        .create();
    let (tx, mut observed) = tokio::sync::mpsc::unbounded_channel();
    let patch = coprocessor
        .mock_stage("graphql.request")
        .with_header("content-type", "application/json")
        .with_body_from_request(move |request| {
            let body: Value = serde_json::from_slice(request.body().unwrap()).unwrap();
            let context = &body["context"];
            let user = &context["hive::operation::name"];
            let mut patch = json!({"userId":user});
            if user == "alice" {
                patch["tenant"] = json!("other");
                patch["hive::authentication::jwt_scopes"] = json!(["read:price"]);
            } else {
                tx.send(context.clone()).unwrap();
            }
            serde_json::to_vec(&json!({"version":1,"control":"continue","context":patch})).unwrap()
        })
        .expect(3)
        .create();
    let router = TestRouter::builder()
        .register_plugin::<EventProviderHttpServerPlugin>()
        .inline_config(format!(
            r#"{CONFIG}
coprocessor:
  url: http://{}/coprocessor
  protocol: http1
  stages:
    router:
      request:
        include: {{ context: true, path: true }}
    graphql:
      request:
        include: {{ context: true }}
"#,
            coprocessor.host_with_port()
        ))
        .build()
        .start()
        .await;
    let mut client = WsClient::new(router.ws().await)
        .init(None, DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT)
        .await
        .unwrap();
    let request = |user: &str| SubscribePayload {
        query: format!("subscription {user} {{ quote(instrumentId: 7) {{ id }} }}"),
        ..Default::default()
    };
    let event = |id| {
        rmp_serde::to_vec_named(&json!({"payload":{"id":id}}))
            .unwrap()
            .into()
    };
    timeout(Duration::from_secs(5), async {
        let mut alice = client.subscribe(request("alice"), None).await.unwrap();
        publish_when_ready(&router, "user:alice", vec![0xc1].into()).await;
        let mut bob = client.subscribe(request("bob"), None).await.unwrap();
        publish_when_ready(&router, "user:bob", event(1)).await;
        publish_when_ready(&router, "user:alice", event(2)).await;
        assert_eq!(
            payload(bob.next().await.unwrap().unwrap())["data"]["quote"]["id"],
            "1"
        );
        assert_eq!(
            payload(alice.next().await.unwrap().unwrap())["data"]["quote"]["id"],
            "2"
        );

        drop(alice);
        while publish(&router, "user:alice", Bytes::new()).await {
            tokio::task::yield_now().await;
        }
        let mut later = client
            .subscribe(
                SubscribePayload {
                    query: "query bob { __typename }".into(),
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        later.next().await.unwrap().unwrap();
        for _ in 0..2 {
            let context = observed.try_recv().unwrap();
            assert_eq!(context["tenant"], "acme");
            assert!(context.get("userId").is_none(), "{context}");
            assert!(
                context.get("hive::authentication::jwt_scopes").is_none(),
                "{context}"
            );
        }
    })
    .await
    .unwrap();
    publishes.assert_async().await;
    upgrade.assert_async().await;
    patch.assert_async().await;
}

#[ntex::test]
async fn should_keep_delivering_events_after_a_slow_entity_fetch() {
    let mut main = mockito::Server::new_async().await;
    let gate = Gate::default();
    let wait = gate.waiter();
    let first_fetch = std::sync::Once::new();
    let entities = main
        .mock("POST", "/")
        .with_header("content-type", "application/json")
        .with_chunked_body(move |writer| {
            first_fetch.call_once(|| wait("main"));
            writer.write_all(br#"{"data":{"_entities":[{"name":"Example"}]}}"#)
        })
        .expect_at_least(2)
        .create_async()
        .await;
    let router = TestRouter::builder()
        .register_plugin::<EventProviderHttpServerPlugin>()
        .inline_config(CONFIG)
        .with_subgraphs_url(main.url())
        .with_subgraph_origins(&["http://main"])
        .build()
        .start()
        .await;
    let mut client = WsClient::new(router.ws().await)
        .init(None, DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT)
        .await
        .unwrap();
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
    publish_when_ready(&router, "quote:7", r#"{"id":7}"#.into()).await;
    timeout(Duration::from_secs(5), async {
        assert_eq!(gate.arrivals(1).await, ["main"]);
        // keep the first entity fetch in flight while overflowing the 3-slot subscription buffer
        for _ in 0..10 {
            assert!(publish(&router, "quote:7", r#"{"id":8}"#.into()).await);
        }
        gate.release();
        let first = payload(stream.next().await.unwrap().unwrap());
        let second = payload(stream.next().await.unwrap().unwrap());
        for _ in 0..2 {
            assert_eq!(payload(stream.next().await.unwrap().unwrap()), second);
        }
        assert!(publish(&router, "quote:7", r#"{"id":9}"#.into()).await);
        let follow_up = payload(stream.next().await.unwrap().unwrap());
        insta::assert_json_snapshot!([first, second, follow_up], @r#"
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
            "data": {
              "updates": {
                "id": "8",
                "name": "Example"
              }
            }
          },
          {
            "data": {
              "updates": {
                "id": "9",
                "name": "Example"
              }
            }
          }
        ]
        "#);
    })
    .await
    .unwrap();
    entities.assert_async().await;
}

#[ntex::test]
async fn should_not_trip_the_breaker_on_invalid_event_subscriptions() {
    let router = TestRouter::builder()
        .register_plugin::<EventProviderHttpServerPlugin>()
        .inline_config(format!(
            r#"{CONFIG}
traffic_shaping:
  all:
    circuit_breaker:
      enabled: true
      error_threshold: 50%
      volume_threshold: 2
      reset_timeout: 30s
"#
        ))
        .build()
        .start()
        .await;
    let mut client = WsClient::new(router.ws().await)
        .init(None, DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT)
        .await
        .unwrap();
    timeout(Duration::from_secs(5), async {
        for _ in 0..3 {
            let errors = subscribe_expect_error(
                &mut client,
                SubscribePayload {
                    query: "subscription { updates { id } }".into(),
                    ..Default::default()
                },
            )
            .await;
            assert_eq!(
                json!(errors)[0]["extensions"]["code"],
                "EVENT_SUBSCRIPTION_NO_CHANNELS"
            );
        }
        let mut stream = client
            .subscribe(
                SubscribePayload {
                    query: "subscription { updates(ids: [7]) { id } }".into(),
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        publish_when_ready(&router, "quote:7", r#"{"id":7}"#.into()).await;
        insta::assert_json_snapshot!(payload(stream.next().await.unwrap().unwrap()), @r#"
        {
          "data": {
            "updates": {
              "id": "7"
            }
          }
        }
        "#);
    })
    .await
    .unwrap();
}

#[ntex::test]
async fn should_report_no_channels_as_an_operation_error() {
    let router = TestRouter::builder()
        .register_plugin::<EventProviderHttpServerPlugin>()
        .inline_config(CONFIG)
        .build()
        .start()
        .await;
    let mut client = WsClient::new(router.ws().await)
        .init(None, DEFAULT_WEBSOCKET_CONNECTION_ACK_TIMEOUT)
        .await
        .unwrap();
    let errors = subscribe_expect_error(
        &mut client,
        SubscribePayload {
            query: "subscription { updates { id } }".into(),
            ..Default::default()
        },
    )
    .await;
    insta::assert_json_snapshot!(errors, @r#"
    [
      {
        "message": "Internal server error",
        "extensions": {
          "code": "EVENT_SUBSCRIPTION_NO_CHANNELS"
        }
      }
    ]
    "#);
}

#[derive(Default)]
struct TestProvider;

#[hive_router::async_trait]
impl RouterPlugin for TestProvider {
    type Config = ();

    fn plugin_name() -> &'static str {
        "test_provider"
    }

    fn on_plugin_init(mut payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        payload.register_event_provider("bus", Arc::new(Self))?;
        payload.initialize_plugin_with_defaults()
    }
}

static SETUP_STARTED: tokio::sync::Notify = tokio::sync::Notify::const_new();
static SETUP_DROPPED: LazyLock<CancellationToken> = LazyLock::new(CancellationToken::new);

#[hive_router::async_trait]
impl EventProvider for TestProvider {
    async fn subscribe(
        &self,
        subscription: &EventSubscription<'_>,
    ) -> Result<BoxStream<'static, Result<EventMessage, EventProviderError>>, EventProviderError>
    {
        if subscription.channels() == ["quote:1"] {
            // signal from inside setup so complete can't race ahead of the provider
            let _guard = SETUP_DROPPED.clone().drop_guard();
            SETUP_STARTED.notify_one();
            return std::future::pending().await;
        }
        Ok(futures::stream::iter([
            Ok(EventMessage::new(r#"{"id":2}"#)),
            Err(EventProviderError::new("disconnected")),
        ])
        .boxed())
    }
}

async fn provider_router() -> TestRouter<Started> {
    TestRouter::builder()
        .register_plugin::<TestProvider>()
        .inline_config(
            CONFIG.replace("event_provider_http_server", TestProvider::plugin_name())
                + "\ntraffic_shaping:\n  all: { request_timeout: 30s }",
        )
        .build()
        .start()
        .await
}

#[ntex::test]
async fn client_complete_drops_event_provider_setup() {
    let router = provider_router().await;
    let mut client = RawWebSocketClient::connect(&router).await;
    timeout(Duration::from_secs(5), async {
        client
            .subscribe("a", "subscription { updates(ids: [1]) { id } }")
            .await;
        SETUP_STARTED.notified().await;
        client.complete("a").await;
        SETUP_DROPPED.cancelled().await;
    })
    .await
    .expect("complete should cancel provider setup before the subgraph timeout");
}

#[ntex::test]
async fn event_provider_stream_error_ends_only_the_operation() {
    let router = provider_router().await;
    let mut client = RawWebSocketClient::connect(&router).await;
    client
        .subscribe("a", "subscription { updates(ids: [2]) { id } }")
        .await;
    let event: Value = serde_json::from_str(&client.next_text().await).unwrap();
    assert_eq!(event["payload"]["data"]["updates"]["id"], "2");
    let error: Value = serde_json::from_str(&client.next_text().await).unwrap();
    assert_eq!(error["type"], "error");
    assert_eq!(error["id"], "a");
    assert_eq!(
        error["payload"][0]["extensions"]["code"],
        "EVENT_PROVIDER_ERROR"
    );
    assert_eq!(error["payload"][0]["extensions"]["service"], "events");

    // the next frame must belong to the query, not a trailing complete or a socket close
    client.subscribe("b", "query { __typename }").await;
    let next: Value = serde_json::from_str(&client.next_text().await).unwrap();
    assert_eq!(next["id"], "b");
    assert_eq!(next["type"], "next");
}
