use sonic_rs::json;

use crate::testkit::{some_header_map, ClientResponseExt, ResponseLike, TestRouter, TestSubgraphs};

#[ntex::test]
async fn should_layer_header_rules_before_encoding_the_body() {
    let upstream = TestSubgraphs::builder()
        .with_on_request(|_| {
            Some(ResponseLike::new(
                http::StatusCode::OK,
                Some(r#""updated""#.into()),
                some_header_map! { http::header::SET_COOKIE => "private=1" },
            ))
        })
        .build()
        .start()
        .await;
    let router = TestRouter::builder()
        .inline_config(
            r#"
            supergraph:
              source: file
              path: ../bin/router/src/query_planner/tests/fixtures/connectors/runtime/supergraph.graphql
            error_masking:
              all:
                enabled: false

            headers:
              all:
                request:
                  - insert: { name: x-graphql-only, value: private }
                response:
                  - propagate: { named: set-cookie, algorithm: append }
              connector:
                all:
                  request:
                    - insert: { name: x-shared, value: default }
                    - insert: { name: x-legacy, value: remove }
                sources:
                  warehouse.warehouse:
                    request:
                      - remove: { named: x-legacy }
                      - propagate:
                          named: [x-part-one]
                          matching: ['^x-part-', '^host$', '^accept', '^content-type$']
                          exclude: ['^x-part-no$']
                          rename: x-shared
                      - propagate: { named: x-missing, rename: x-shared }
                      - insert: { name: x-subgraph, expression: '.subgraph.name' }
                      - insert: { name: content-type, value: application/x-www-form-urlencoded }
            "#,
        )
        .with_subgraphs(&upstream)
        .build()
        .start()
        .await;
    let response = router
        .serv()
        .post(router.graphql_path())
        .header("content-type", "application/json")
        .header("accept", "application/graphql-response+json")
        .header("x-part-one", "a")
        .header("x-part-one", "b")
        .header("x-part-two", "c")
        .header("x-part-no", "excluded")
        .send_json(&json!({"query": r#"mutation { update(id:"a b") }"#}))
        .await
        .unwrap();
    assert!(!response.headers().contains_key(http::header::SET_COOKIE));
    insta::assert_snapshot!(response.json_body_string_pretty().await, @r#"
    {
      "data": {
        "update": "updated"
      }
    }
    "#);

    let requests = upstream.get_requests_log("v1/catalog/update").unwrap();
    let [request] = requests.as_slice() else {
        panic!("expected one connector request, got {}", requests.len());
    };
    let values = |name: &str| {
        request
            .headers
            .get_all(name)
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect::<Vec<_>>()
    };
    let mut shared = values("x-shared");
    shared.sort_unstable();
    assert_eq!(shared, ["a", "b", "c"]);
    assert_eq!(values("x-subgraph"), ["warehouse"]);
    assert_eq!(
        values("content-type"),
        ["application/x-www-form-urlencoded"]
    );
    assert_eq!(values("accept-encoding"), ["gzip, deflate, br, zstd"]);
    assert!(!request.headers.contains_key("x-legacy"));
    assert!(!request.headers.contains_key("x-graphql-only"));
    assert_eq!(request.body.as_deref(), Some(&b"id=a+b"[..]));
}
