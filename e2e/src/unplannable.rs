//! Operations that pass validation, but that the planner can't plan: the client gets a GraphQL
//! error, and the router goes on

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use hive_router::{
    async_trait,
    plugins::{
        hooks::{
            on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
            on_query_plan::{OnQueryPlanStartHookPayload, OnQueryPlanStartHookResult},
        },
        plugin_trait::{RouterPlugin, StartHookPayload},
    },
};
use serde_json::{json, Value};
use tempfile::{NamedTempFile, TempPath};

use crate::testkit::{
    mock_subgraphs::mock_subgraphs, some_header_map, ClientResponseExt, Started, TestRouter,
    TestRouterBuilder, TestSubgraphs,
};

/// `animals` is fetched again from `c`, where the two `x` can't be in one selection
const CLASH: &str = "{ book { animals { ... on Cat { x: name } ... on Dog { x: nick } } } }";
const DEFERRED: &str =
    "{ book { animals { ... on Cat { x: name } ... @defer { ... on Dog { x: nick } } } } }";
const FINE: &str = "{ book { id } }";

fn temp_file(suffix: &str, content: &str) -> TempPath {
    let file = NamedTempFile::with_suffix(suffix).unwrap();
    std::fs::write(file.path(), content).unwrap();
    file.into_temp_path()
}

struct Setup {
    router: TestRouter<Started>,
    _subgraphs: TestSubgraphs<Started>,
    _files: [TempPath; 2],
}

async fn start(
    extra_config: &str,
    with: impl FnOnce(TestRouterBuilder) -> TestRouterBuilder,
) -> Setup {
    let supergraph =
        include_str!("../../bin/router/fixture/tests/provides-on-interface.supergraph.graphql")
            .replace("http://localhost:4200", "http://0.0.0.0:4200")
            .replace(
                "  age: Int @join__field(graph: C)",
                "  age: Int @join__field(graph: C)\n  nick: String @join__field(graph: C)",
            );
    let supergraph = temp_file(".graphql", &supergraph);
    let documents = temp_file(".json", &json!({ "clash": CLASH }).to_string());
    let subgraphs = TestSubgraphs::builder()
        .with_on_request(mock_subgraphs(json!({
            "provides-on-interface/a": { "query": { "book": { "__typename": "Book", "id": "1" } } }
        })))
        .build()
        .start()
        .await;
    let config = format!(
        r#"
supergraph:
  source: file
  path: {}
persisted_documents:
  enabled: true
  require_id: false
  storage:
    type: file
    path: {}
{extra_config}"#,
        supergraph.display(),
        documents.display(),
    );
    let router = with(
        TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(config),
    )
    .build()
    .start()
    .await;
    Setup {
        router,
        _subgraphs: subgraphs,
        _files: [supergraph, documents],
    }
}

impl Setup {
    /// Status and body of the response to `request`
    async fn send(&self, request: Value, accept: Option<&str>) -> (u16, Value) {
        let headers = accept.and_then(|accept| some_header_map!(http::header::ACCEPT => accept));
        let response = self
            .router
            .send_post_request("/graphql", sonic_rs::to_value(&request).unwrap(), headers)
            .await;
        let status = response.status().as_u16();
        let body = response.string_body().await;
        let body = serde_json::from_str(&body).unwrap_or(Value::String(body));
        (status, body)
    }
}

fn failed() -> (u16, Value) {
    let error = json!({
        "message": "Internal server error",
        "extensions": { "code": "QUERY_PLAN_BUILD_FAILED" }
    });
    (500, json!({ "errors": [error] }))
}

fn found() -> (u16, Value) {
    (200, json!({ "data": { "book": { "id": "1" } } }))
}

#[ntex::test]
async fn clients_get_a_graphql_error() {
    let setup = start("defer:\n  enabled: true\n", |router| router).await;

    for request in [json!({ "query": CLASH }), json!({ "documentId": "clash" })] {
        assert_eq!(
            setup.send(request.clone(), None).await,
            failed(),
            "{request}"
        );
    }
    let deferred = json!({ "query": DEFERRED });
    let accept = "multipart/mixed;deferSpec=20220824, application/json";
    // with these types an error is a `200`
    assert_eq!(setup.send(deferred, Some(accept)).await, (200, failed().1));

    let fine = setup.send(json!({ "query": FINE }), None).await;
    assert_eq!(fine, found());
}

static PLANNED: AtomicUsize = AtomicUsize::new(0);

/// Holds a request right before it's planned, so the next one comes in meanwhile
struct Hold;

#[async_trait]
impl RouterPlugin for Hold {
    type Config = ();
    fn plugin_name() -> &'static str {
        "hold"
    }
    fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
        payload.initialize_plugin(Self)
    }
    async fn on_query_plan<'exec>(
        &'exec self,
        payload: OnQueryPlanStartHookPayload<'exec>,
    ) -> OnQueryPlanStartHookResult<'exec> {
        PLANNED.fetch_add(1, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(500)).await;
        payload.proceed()
    }
}

/// Two identical requests in flight, sharing the work (`dedupe`) or not: both get the error
#[ntex::test]
async fn identical_requests_in_flight_all_get_the_error() {
    for (dedupe, planned) in [(true, 1), (false, 2)] {
        let config = format!(
            "traffic_shaping:\n  router:\n    dedupe:\n      enabled: {dedupe}\nplugins:\n  hold:\n    enabled: true\n"
        );
        let setup = start(&config, |router| router.register_plugin::<Hold>()).await;
        let twice = |query| {
            let request = json!({ "query": query });
            futures::future::join(setup.send(request.clone(), None), setup.send(request, None))
        };

        PLANNED.store(0, Ordering::Relaxed);
        assert_eq!(twice(FINE).await, (found(), found()));
        // the two do meet in the router
        assert_eq!(PLANNED.load(Ordering::Relaxed), planned, "dedupe: {dedupe}");

        assert_eq!(twice(CLASH).await, (failed(), failed()), "dedupe: {dedupe}");
    }
}
