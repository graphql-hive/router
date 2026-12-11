use serde_json::{json, Value};

use crate::testkit::{
    coprocessor::TestCoprocessor, some_header_map, ClientResponseExt, TestRouter,
};
use hive_router::plugins::{
    hooks::{
        on_execute::{OnExecuteStartHookPayload, OnExecuteStartHookResult},
        on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
        on_subgraph_execute::{
            OnSubgraphExecuteStartHookPayload, OnSubgraphExecuteStartHookResult,
        },
        on_subgraph_http_request::{
            OnSubgraphHttpRequestHookPayload, OnSubgraphHttpRequestHookResult,
        },
    },
    plugin_trait::{RouterPlugin, StartHookPayload},
};
use sonic_rs::JsonValueTrait;

#[ntex::test]
async fn should_read_custom_coprocessor_context_without_plugins() {
    let mut coprocessor = TestCoprocessor::new().await;
    let host = coprocessor.host_with_port();
    let patches = ["eu", "us"].map(|tenant| {
        coprocessor
            .mock_stage_with_matcher("graphql.request", move |payload| {
                payload["headers"].get("x-tenant").is_some_and(|value| {
                    value == &sonic_rs::json!([tenant]) || value == &sonic_rs::json!(tenant)
                })
            })
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "version": 1,
                    "control": "continue",
                    "context": {"tenant.info": {"id": tenant, "features": [true, 2]}}
                })
                .to_string(),
            )
            .expect(1)
            .create()
    });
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
              router:
                dedupe:
                  enabled: true
                  headers: {{ include: [x-tenant] }}
            coprocessor:
              url: http://{host}/coprocessor
              protocol: http1
              stages:
                graphql:
                  request:
                    include: {{ headers: true }}
            "#,
        ))
        .with_subgraphs_url("http://127.0.0.1:1".to_owned())
        .build()
        .start()
        .await;
    let request = |tenant: &'static str| {
        let router = &router;
        async move {
            router
                .send_graphql_request(
                    "query Named { contextInput }",
                    None,
                    some_header_map! {
                        "x-tenant" => tenant
                    },
                )
                .await
                .json_body()
                .await
        }
    };
    let (eu, us) = tokio::join!(request("eu"), request("us"));
    for (tenant, response) in [("eu", eu), ("us", us)] {
        let mapped: Value =
            serde_json::from_str(response["data"]["contextInput"].as_str().unwrap()).unwrap();
        assert_eq!(
            mapped,
            json!({"tenant": {"id": tenant, "features": [true, 2]}})
        );
    }
    for patch in patches {
        patch.assert_async().await;
    }
}

#[derive(Default)]
struct ContextPlugin;

#[hive_router::async_trait]
impl RouterPlugin for ContextPlugin {
    type Config = ();

    fn plugin_name() -> &'static str {
        "connector_context"
    }

    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        payload.initialize_plugin_with_defaults()
    }

    async fn on_execute<'exec>(
        &'exec self,
        payload: OnExecuteStartHookPayload<'exec>,
    ) -> OnExecuteStartHookResult<'exec> {
        let context = payload.request_context.read().unwrap();
        assert_eq!(
            context.operation().name().map(String::as_str),
            Some("Named")
        );
        payload.proceed()
    }

    async fn on_subgraph_execute<'exec>(
        &'exec self,
        _: OnSubgraphExecuteStartHookPayload<'exec>,
    ) -> OnSubgraphExecuteStartHookResult<'exec> {
        panic!("connector fetch ran a GraphQL subgraph execution hook");
    }

    async fn on_subgraph_http_request<'exec>(
        &'exec self,
        _: OnSubgraphHttpRequestHookPayload<'exec>,
    ) -> OnSubgraphHttpRequestHookResult<'exec> {
        panic!("connector fetch ran a GraphQL subgraph HTTP hook");
    }
}

#[ntex::test]
async fn should_read_custom_coprocessor_context_with_plugins() {
    let mut coprocessor = TestCoprocessor::new().await;
    let host = coprocessor.host_with_port();
    let patch = coprocessor
        .mock_stage_with_matcher("graphql.request", |_| true)
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "version": 1,
                "control": "continue",
                "context": {"tenant.info": {"id": "coprocessor"}}
            })
            .to_string(),
        )
        .expect(1)
        .create();
    let mut upstream = mockito::Server::new_async().await;
    let plain = upstream
        .mock("GET", "/plain/hook")
        .with_body(r#""rest""#)
        .create_async()
        .await;
    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            plugins:
              connector_context:
                enabled: true
            coprocessor:
              url: http://{host}/coprocessor
              protocol: http1
              stages:
                graphql:
                  request:
                    include: {{ headers: true }}
            "#,
        ))
        .with_subgraphs_url(upstream.url())
        .register_plugin::<ContextPlugin>()
        .build()
        .start()
        .await;
    let response = router
        .send_graphql_request(
            r#"query Named { contextInput plain(id: "hook") }"#,
            None,
            None,
        )
        .await
        .string_body()
        .await;
    let response: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(
        response["data"]["contextInput"],
        r#"{"tenant":{"id":"coprocessor"}}"#
    );
    assert_eq!(response["data"]["plain"], "rest");
    plain.assert_async().await;
    patch.assert_async().await;
}
