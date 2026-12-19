use std::time::Duration;

use hive_router::{
    executor::response::{subgraph_response::SubgraphResponse, value::Value},
    plugins::{
        hooks::{
            on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
            on_subgraph_execute::{
                OnSubgraphExecuteEndHookPayload, OnSubgraphExecuteStartHookPayload,
                OnSubgraphExecuteStartHookResult,
            },
        },
        plugin_trait::{EndHookPayload, RouterPlugin, StartHookPayload},
    },
};

use crate::testkit::{Started, TestRouter, TestSubgraphs};

#[derive(Default)]
struct AddHeader;

#[hive_router::async_trait]
impl RouterPlugin for AddHeader {
    type Config = ();

    fn plugin_name() -> &'static str {
        "add_header"
    }

    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        payload.initialize_plugin_with_defaults()
    }

    async fn on_subgraph_execute<'exec>(
        &'exec self,
        mut payload: OnSubgraphExecuteStartHookPayload<'exec>,
    ) -> OnSubgraphExecuteStartHookResult<'exec> {
        payload
            .execution_request
            .headers
            .insert("x-first", "injected".parse().unwrap());
        payload.on_end(|mut end: OnSubgraphExecuteEndHookPayload<'exec>| {
            end.execution_result.data =
                Value::Object(vec![("reviewAdded", end.execution_result.data)]);
            end.proceed()
        })
    }
}

#[derive(Default)]
struct SecondPlugin;

#[hive_router::async_trait]
impl RouterPlugin for SecondPlugin {
    type Config = ();

    fn plugin_name() -> &'static str {
        "second"
    }

    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        payload.initialize_plugin_with_defaults()
    }

    async fn on_subgraph_execute<'exec>(
        &'exec self,
        mut payload: OnSubgraphExecuteStartHookPayload<'exec>,
    ) -> OnSubgraphExecuteStartHookResult<'exec> {
        if let Some(review) = payload.router_http_request.headers.get("x-review") {
            return payload.end_with_response(SubgraphResponse {
                data: sonic_rs::from_slice(review.as_bytes()).unwrap(),
                ..Default::default()
            });
        }
        let headers = &mut payload.execution_request.headers;
        headers.insert("x-second", headers["x-first"].clone());
        payload.proceed()
    }
}

async fn subscribe(second: bool, review: Option<&str>) -> (TestSubgraphs<Started>, String) {
    let subgraphs = TestSubgraphs::builder()
        .with_http_streaming_subscriptions_protocol(
            subgraphs::HTTPStreamingSubscriptionProtocol::SseOnly,
        )
        .build()
        .start()
        .await;
    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(format!(
            r#"
            supergraph: {{ source: file, path: supergraph.graphql }}
            subscriptions: {{ enabled: true }}
            plugins:
              add_header: {{ enabled: true }}
              second: {{ enabled: {second} }}
            "#,
        ))
        .register_plugin::<AddHeader>()
        .register_plugin::<SecondPlugin>()
        .build()
        .start()
        .await;
    let mut headers = http::HeaderMap::new();
    headers.insert(http::header::ACCEPT, "text/event-stream".parse().unwrap());
    if let Some(review) = review {
        headers.insert("x-review", review.parse().unwrap());
    }
    let response = router
        .send_graphql_request(
            "subscription { reviewAdded(intervalInMs: 0) { product { upc } } }",
            None,
            Some(headers),
        )
        .await;
    assert_eq!(response.status(), 200);
    let body = tokio::time::timeout(Duration::from_secs(5), response.body())
        .await
        .unwrap()
        .unwrap();
    (subgraphs, String::from_utf8(body.to_vec()).unwrap())
}

#[ntex::test]
async fn injects_headers_into_subscription_setup() {
    let (subgraphs, body) = subscribe(false, None).await;
    assert!(body.contains(r#""upc":"1""#), "{body}");
    let requests = subgraphs.get_requests_log("reviews").unwrap();
    assert_eq!(requests[0].headers["x-first"], "injected");
}

#[ntex::test]
async fn chains_plugins_on_subscription_setup() {
    let (subgraphs, _) = subscribe(true, None).await;
    let requests = subgraphs.get_requests_log("reviews").unwrap();
    assert_eq!(requests[0].headers["x-first"], "injected");
    assert_eq!(requests[0].headers["x-second"], "injected");
}

#[ntex::test]
async fn short_circuit_runs_end_hooks_and_emits_one_response() {
    let (subgraphs, body) = subscribe(true, Some(r#"{"product":{"upc":"plugin"}}"#)).await;
    assert!(subgraphs
        .get_requests_log("reviews")
        .unwrap_or_default()
        .is_empty());
    insta::assert_snapshot!(body, @r#"
    event: next
    data: {"data":{"reviewAdded":{"product":{"upc":"plugin"}}}}

    event: complete
    "#);
}
