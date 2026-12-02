use crate::testkit::{ClientResponseExt, TestRouter};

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
