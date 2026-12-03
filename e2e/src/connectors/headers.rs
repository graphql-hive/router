use super::*;
use crate::testkit::ResponseLike;

#[ntex::test]
async fn connectors_layer_header_rules_before_encoding_the_body() {
    let upstream = TestSubgraphs::builder()
        .with_on_request(|req| {
            let observed = |name: &str| {
                req.headers
                    .get_all(name)
                    .iter()
                    .map(|value| value.to_str().unwrap().to_owned())
                    .collect::<Vec<_>>()
            };
            Some(ResponseLike::new(
                http::StatusCode::OK,
                Some(
                    json!({
                        "values": observed("x-shared"),
                        "subgraph": observed("x-subgraph"),
                        "legacy": observed("x-legacy"),
                        "graph": observed("x-graphql-only"),
                        "acceptEncoding": observed("accept-encoding"),
                        "contentType": observed("content-type"),
                        "body": req.body.as_deref().map(|body| std::str::from_utf8(body).unwrap()),
                    })
                    .to_string(),
                )
                .map(|body| serde_json::to_string(&body).unwrap()),
                Some(http::HeaderMap::from_iter([(
                    http::header::SET_COOKIE,
                    http::HeaderValue::from_static("private=1"),
                )])),
            ))
        })
        .build()
        .start()
        .await;
    let router = runtime(
        &upstream.url(),
        r#"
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
    let response: Value = serde_json::from_str(&response.json_body().await.to_string()).unwrap();
    let mut body: Value =
        serde_json::from_str(response["data"]["update"].as_str().unwrap()).unwrap();
    body["values"]
        .as_array_mut()
        .unwrap()
        .sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    assert_eq!(
        body,
        json!({
            "values": ["a","b","c"], "subgraph": ["warehouse"], "legacy": [], "graph": [],
            "contentType": ["application/x-www-form-urlencoded"],
            "acceptEncoding": ["gzip, deflate, br, zstd"], "body": "id=a+b"
        })
    );
}
