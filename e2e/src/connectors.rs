use crate::testkit::{ClientResponseExt, TestRouter, TestSubgraphs};

#[ntex::test]
async fn connectors_supergraph_loads_with_none_routing_urls() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../bin/router/src/query_planner/tests/fixtures/connectors/catalog/supergraph.graphql"
    );
    let router = TestRouter::builder()
        .inline_config(format!("supergraph:\n  source: file\n  path: {path}\n"))
        .build()
        .start()
        .await;

    let response = router
        .send_graphql_request("{ __typename }", None, None)
        .await;
    assert!(response.status().is_success());
    assert_eq!(
        response.json_body().await,
        sonic_rs::json!({"data": {"__typename": "Query"}})
    );
}

#[ntex::test]
async fn connectors_never_send_graphql_to_the_routing_url() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../bin/router/src/query_planner/tests/fixtures/connectors/inventory/supergraph.graphql"
    );
    let subgraphs = TestSubgraphs::builder().build().start().await;
    let router = TestRouter::builder()
        .inline_config(format!(
            "supergraph:\n  source: file\n  path: {path}\noverride_subgraph_urls:\n  subgraphs:\n    rest_Query_stock_0:\n      url: \"{}/connector\"\n",
            subgraphs.url()
        ))
        .build()
        .start()
        .await;

    let response = router
        .send_graphql_request("{ stock { color } }", None, None)
        .await;
    assert!(response.status().is_success());
    let body = response.json_body().await;
    assert!(
        body.to_string().contains("CONNECTOR_EXECUTION_ERROR"),
        "{body}"
    );
    assert!(subgraphs
        .get_requests_log("connector")
        .unwrap_or_default()
        .is_empty());
}
