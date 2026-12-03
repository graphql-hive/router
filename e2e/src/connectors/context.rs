use super::*;
use crate::testkit::coprocessor::TestCoprocessor;
use hive_router::plugins::{
    hooks::{
        on_execute::{OnExecuteStartHookPayload, OnExecuteStartHookResult},
        on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
    },
    plugin_trait::{RouterPlugin, StartHookPayload},
};

#[ntex::test]
async fn connectors_read_custom_coprocessor_context_without_plugins() {
    let mut coprocessor = TestCoprocessor::new().await;
    let host = coprocessor.host_with_port();
    let patch = coprocessor
        .mock_stage_with_matcher("graphql.request", |_| true)
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "version": 1, "control": "continue",
                "context": {"tenant.info": {"id": "eu", "features": [true, 2]}}
            })
            .to_string(),
        )
        .expect(1)
        .create();
    let router = runtime(
        "http://127.0.0.1:1",
        &format!(
            r#"
coprocessor:
  url: http://{host}/coprocessor
  protocol: http1
  stages:
    graphql:
      request: {{}}
"#
        ),
    )
    .await;
    let response = router
        .send_graphql_request("query Named { contextInput }", None, None)
        .await
        .json_body()
        .await;
    let response: Value = serde_json::from_str(&response.to_string()).unwrap();
    let mapped: Value =
        serde_json::from_str(response["data"]["contextInput"].as_str().unwrap()).unwrap();
    assert_eq!(
        mapped,
        json!({"tenant": {"id": "eu", "features": [true, 2]}})
    );
    patch.assert_async().await;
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
        let api = &payload.request_context;
        {
            let mut context = api.write().unwrap();
            assert!(context
                .set_custom("hive::operation::name", sonic_rs::json!("rejected"))
                .is_err());
            context
                .set_custom("tenant.info", sonic_rs::json!({"id": "plugin"}))
                .unwrap();
            context
                .set_custom("temporary", sonic_rs::json!(true))
                .unwrap();
            context
                .set_custom("temporary", sonic_rs::Value::default())
                .unwrap();
        }
        let snapshot = api.read().unwrap();
        assert!(snapshot.get_custom("tenant.info").is_some());
        assert!(snapshot.get_custom("temporary").is_none());
        payload.proceed()
    }
}

#[ntex::test]
async fn connectors_read_custom_rust_context_from_operation_hook() {
    let router = TestRouter::builder()
        .inline_config(format!(
            r#"
supergraph:
  source: file
  path: {RUNTIME_FIXTURE}
plugins:
  connector_context:
    enabled: true
"#
        ))
        .register_plugin::<ContextPlugin>()
        .build()
        .start()
        .await;
    let response = router
        .send_graphql_request("query Named { contextInput }", None, None)
        .await
        .json_body()
        .await;
    let response: Value = serde_json::from_str(&response.to_string()).unwrap();
    assert_eq!(
        response["data"]["contextInput"],
        r#"{"tenant":{"id":"plugin"}}"#
    );
}
