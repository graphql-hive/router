use sonic_rs::{json, JsonContainerTrait, JsonValueTrait, Value};

use crate::testkit::{coprocessor::TestCoprocessor, ClientResponseExt, TestRouter, TestSubgraphs};

const QUERY: &str = "{ me { id } topProducts(first: 1) { upc price shippingEstimate } }";

/// A stage answer that authenticates the request with the given scopes, the way a coprocessor
/// would after checking a session cookie
fn authenticating(scopes: &[&str]) -> String {
    json!({
        "version": 1,
        "control": "continue",
        "context": {
            "hive::authentication::jwt_status": true,
            "hive::authentication::jwt_scopes": scopes,
        }
    })
    .to_string()
}

fn router_config(host: &str, stage: &str) -> String {
    let stage = match stage {
        "router.request" => "router:\n                    request:",
        _ => "graphql:\n                    analysis:",
    };
    format!(
        r#"
            supergraph:
              source: file
              path: supergraph-authz.graphql
            coprocessor:
              url: http://{host}/coprocessor
              protocol: http1
              stages:
                  {stage}
                      include:
                        context: true
            "#
    )
}

/// The data, and the sorted paths the errors say were denied
fn summary(body: &Value) -> (String, Vec<String>) {
    let data = sonic_rs::to_string(&body["data"]).unwrap();
    let mut denied: Vec<String> = body["errors"]
        .as_array()
        .map(|errors| {
            errors
                .iter()
                .filter_map(|error| error["extensions"]["affectedPath"].as_str())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    denied.sort();
    (data, denied)
}

async fn authenticates_at(stage: &str) {
    let subgraphs = TestSubgraphs::builder().build().start().await;
    let mut coprocessor = TestCoprocessor::new().await;
    let host = coprocessor.host_with_port();
    let mock = coprocessor
        .mock_stage(stage)
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(authenticating(&["read:price"]))
        .expect(1)
        .create();

    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(router_config(&host, stage))
        .build()
        .start()
        .await;

    let body = router
        .send_graphql_request(QUERY, None, None)
        .await
        .json_body()
        .await;
    assert_eq!(
        summary(&body),
        (
            r#"{"me":{"id":"1"},"topProducts":[{"upc":"1","price":899,"shippingEstimate":null}]}"#
                .to_string(),
            vec!["topProducts.shippingEstimate".to_string()]
        ),
        "{body}"
    );
    mock.assert_async().await;
}

/// `@authenticated` and `@requiresScopes` are checked against what the coprocessor set, without
/// the `jwt` module
#[ntex::test]
async fn coprocessor_authenticates_at_router_request() {
    authenticates_at("router.request").await;
}

#[ntex::test]
async fn coprocessor_authenticates_at_graphql_analysis() {
    authenticates_at("graphql.analysis").await;
}

/// A value of the wrong type is turned down, not read as anonymous
#[ntex::test]
async fn wrong_type_is_turned_down() {
    let subgraphs = TestSubgraphs::builder().build().start().await;
    let mut coprocessor = TestCoprocessor::new().await;
    let host = coprocessor.host_with_port();
    let _mock = coprocessor
        .mock_stage("router.request")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            json!({
                "version": 1,
                "control": "continue",
                "context": { "hive::authentication::jwt_scopes": "read:price" }
            })
            .to_string(),
        )
        .create();

    let router = TestRouter::builder()
        .with_subgraphs(&subgraphs)
        .inline_config(router_config(&host, "router.request"))
        .build()
        .start()
        .await;

    let response = router.send_graphql_request(QUERY, None, None).await;
    assert!(!response.status().is_success(), "{}", response.status());
}
