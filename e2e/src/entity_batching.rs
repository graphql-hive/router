#[cfg(test)]
mod entity_batching_e2e_tests {
    use std::collections::BTreeMap;

    use serde_json::json;
    use sonic_rs::JsonValueTrait;

    use crate::testkit::{
        mock_subgraphs::mock_subgraphs, ClientResponseExt, ResponseLike, TestRouter, TestSubgraphs,
    };

    #[ntex::test]
    async fn measure_bench_operation_subgraph_calls() {
        let subgraphs = TestSubgraphs::builder().build().start().await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: supergraph.graphql
                  traffic_shaping:
                    all:
                      dedupe_enabled: false
                  "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(include_str!("../../bench/operation.graphql"), None, None)
            .await;

        assert!(res.status().is_success(), "Expected 200 OK");

        let json_body = res.json_body().await;

        assert!(json_body["data"].is_object());
        assert!(
            json_body["errors"].is_null(),
            "expected no GraphQL errors in bench operation response"
        );

        let mut subgraph_request_counts: BTreeMap<&str, usize> = BTreeMap::new();
        for subgraph in ["accounts", "inventory", "products", "reviews"] {
            let request_count = subgraphs
                .get_requests_log(subgraph)
                .map_or(0, |requests| requests.len());
            subgraph_request_counts.insert(subgraph, request_count);
        }

        insta::assert_snapshot!(
            sonic_rs::to_string_pretty(&subgraph_request_counts).unwrap(),
            @r#"
        {
          "accounts": 2,
          "inventory": 1,
          "products": 2,
          "reviews": 1
        }
        "#
        );
    }

    #[ntex::test]
    async fn max_aliases_per_request_splits_batches() {
        let mut data = Vec::new();
        let mut counts = Vec::new();
        for max_aliases in [15, 1] {
            let subgraphs = TestSubgraphs::builder().build().start().await;
            let router = TestRouter::builder()
                .with_subgraphs(&subgraphs)
                .inline_config(format!(
                    r#"
                      supergraph:
                        source: file
                        path: supergraph.graphql
                      traffic_shaping:
                        all:
                          dedupe_enabled: false
                          max_aliases_per_request: {max_aliases}
                      "#,
                ))
                .build()
                .start()
                .await;

            let res = router
                .send_graphql_request(include_str!("../../bench/operation.graphql"), None, None)
                .await;
            assert!(res.status().is_success(), "Expected 200 OK");
            let json_body = res.json_body().await;
            assert!(json_body["errors"].is_null(), "expected no GraphQL errors");
            data.push(sonic_rs::to_string(&json_body["data"]).unwrap());

            let mut subgraph_request_counts: BTreeMap<&str, usize> = BTreeMap::new();
            for subgraph in ["accounts", "inventory", "products", "reviews"] {
                let requests = subgraphs.get_requests_log(subgraph).unwrap_or_default();
                for request in &requests {
                    let body = String::from_utf8_lossy(request.body.as_deref().unwrap_or_default());
                    let calls = body.matches("_entities(").count();
                    assert!(
                        calls <= max_aliases,
                        "{calls} entity calls in one request, at most {max_aliases} allowed: {body}"
                    );
                }
                subgraph_request_counts.insert(subgraph, requests.len());
            }
            counts.push(subgraph_request_counts);
        }

        assert_eq!(
            data[0], data[1],
            "splitting batches must not change the data"
        );
        // The products at all four places go to inventory in one entity call, so one alias per
        // request doesn't split it. reviews gets a call for users and one for products: those
        // go out in two requests.
        insta::assert_snapshot!(sonic_rs::to_string_pretty(&counts).unwrap(), @r#"
        [
          {
            "accounts": 2,
            "inventory": 1,
            "products": 2,
            "reviews": 1
          },
          {
            "accounts": 2,
            "inventory": 1,
            "products": 2,
            "reviews": 2
          }
        ]
        "#);
    }

    /// The exposed plan is the one that runs: with one alias per request, it has the fetches
    /// the subgraphs get
    #[ntex::test]
    async fn exposed_plan_splits_batches_like_the_run() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: supergraph.graphql
                  query_planner:
                    allow_expose: true
                  traffic_shaping:
                    all:
                      dedupe_enabled: false
                      max_aliases_per_request: 1
                  "#,
            )
            .build()
            .start()
            .await;
        let res = router
            .send_graphql_request(
                include_str!("../../bench/operation.graphql"),
                None,
                crate::some_header_map! {
                    http::header::HeaderName::from_static(hive_router::pipeline::execution::EXPOSE_QUERY_PLAN_HEADER.as_str()) => "true"
                },
            )
            .await;
        let body = res.json_body().await;
        let plan = sonic_rs::to_string(&body["extensions"]["queryPlan"]).unwrap();
        for subgraph in ["accounts", "inventory", "products", "reviews"] {
            let sent = subgraphs
                .get_requests_log(subgraph)
                .map_or(0, |requests| requests.len());
            let planned = plan
                .matches(&format!("\"subgraph\":\"{subgraph}\""))
                .count();
            assert_eq!(planned, sent, "{subgraph}: {plan}");
        }
    }

    #[ntex::test]
    /// `first` calls `c` under `$x`, `second` under `$x && !$y`: one request, an alias each, `[]`
    /// for the one that's off, and no request with both off.
    async fn entity_calls_under_other_conditions_share_one_request() {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mock_subgraphs(json!({
                "b": {
                    "query": { "userInB": { "__typename": "User", "id": "u1", "name": "Ann" } }
                },
                "c": {
                    "entities": [
                        { "__typename": "User", "id": "u1", "name": "Ann", "cName": "c-Ann" }
                    ]
                }
            })))
            .build()
            .start()
            .await;
        // the fixture leaves subgraph URLs empty
        let urls: String = ["a", "b", "c"]
            .iter()
            .map(|name| format!("    {name}:\n      url: \"{}/{name}\"\n", subgraphs.url()))
            .collect();
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(format!(
                "supergraph:\n  source: file\n  path: ../bin/router/fixture/tests/override_requires.supergraph.graphql\noverride_subgraph_urls:\n  subgraphs:\n{urls}"
            ))
            .build()
            .start()
            .await;
        let query = r#"
          query($x: Boolean!, $y: Boolean!) {
            first: userInB { id name ... @include(if: $x) { cName } }
            second: userInB { id name ... @include(if: $x) { ... @skip(if: $y) { cName } } }
          }
        "#;
        let send = |x: bool, y: bool| {
            let variables = sonic_rs::from_str(&json!({ "x": x, "y": y }).to_string()).unwrap();
            router.send_graphql_request(query, Some(variables), None)
        };
        let user = json!({ "id": "u1", "name": "Ann" });

        let body: serde_json::Value =
            serde_json::from_str(&send(true, true).await.string_body().await).unwrap();
        let first = json!({ "id": "u1", "name": "Ann", "cName": "c-Ann" });
        assert_eq!(body, json!({ "data": { "first": first, "second": user } }));
        let requests = subgraphs.get_requests_log("c").unwrap_or_default();
        assert_eq!(requests.len(), 1);
        let request: serde_json::Value =
            serde_json::from_slice(requests[0].body.as_ref().unwrap()).unwrap();
        let mut lists: Vec<usize> = request["variables"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(name, _)| name.starts_with("__batch_reps_"))
            .map(|(_, list)| list.as_array().unwrap().len())
            .collect();
        lists.sort();
        assert_eq!(lists, [0, 1]);

        let body: serde_json::Value =
            serde_json::from_str(&send(false, false).await.string_body().await).unwrap();
        assert_eq!(body, json!({ "data": { "first": user, "second": user } }));
        assert_eq!(subgraphs.get_requests_log("c").unwrap_or_default().len(), 1);
    }

    #[ntex::test]
    /// `c` is down. Its one batched call fills `cName`, a non-null field, in two places. Both
    /// users go null, and the fetch's own error explains them: no extra error per user.
    async fn failed_batch_fetch_explains_its_nulls() {
        let mock = mock_subgraphs(json!({
            "b": {
                "query": { "userInB": { "__typename": "User", "id": "u1", "name": "Ann" } }
            }
        }));
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(move |req| {
                if req.path == "/c" {
                    return Some(ResponseLike {
                        status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        headers: http::HeaderMap::new(),
                        body: None,
                    });
                }
                mock(req)
            })
            .build()
            .start()
            .await;
        let urls: String = ["a", "b", "c"]
            .iter()
            .map(|name| format!("    {name}:\n      url: \"{}/{name}\"\n", subgraphs.url()))
            .collect();
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(format!(
                "supergraph:\n  source: file\n  path: ../bin/router/fixture/tests/override_requires.supergraph.graphql\noverride_subgraph_urls:\n  subgraphs:\n{urls}"
            ))
            .build()
            .start()
            .await;

        let body: serde_json::Value = serde_json::from_str(
            &router
                .send_graphql_request(
                    "{ first: userInB { id cName } second: userInB { id cName } }",
                    None,
                    None,
                )
                .await
                .string_body()
                .await,
        )
        .unwrap();
        assert_eq!(
            body["data"],
            json!({ "first": null, "second": null }),
            "{body}"
        );
        let errors = body["errors"]
            .as_array()
            .expect("an error for the failed fetch");
        assert!(!errors.is_empty(), "{body}");
        assert!(
            errors.iter().all(|error| !error["message"]
                .as_str()
                .unwrap_or_default()
                .starts_with("Cannot return null")),
            "{body}"
        );
        assert_eq!(subgraphs.get_requests_log("c").unwrap_or_default().len(), 1);
    }

    #[ntex::test]
    /// `c` gets `first` and `second` as two aliases in one request. An error of an alias says
    /// that alias's path in `affectedPath`, and one that doesn't point at an entity has no
    /// path: the subgraph's isn't one in the client's response.
    async fn batch_errors_name_their_own_alias() {
        let mock = mock_subgraphs(json!({
            "b": {
                "query": { "userInB": { "__typename": "User", "id": "u1", "name": "Ann" } }
            }
        }));
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(move |req| {
                if req.path != "/c" {
                    return mock(req);
                }
                let user = json!([{ "__typename": "User", "cName": "c-Ann" }]);
                let body = json!({
                    "data": { "_e0": user, "_e1": user },
                    "errors": [
                        { "message": "at", "path": ["_e0", 0, "cName"] },
                        { "message": "whole", "path": ["_e1"] }
                    ]
                });
                Some(ResponseLike {
                    status: axum::http::StatusCode::OK,
                    headers: {
                        let mut headers = http::HeaderMap::new();
                        headers.insert(
                            http::header::CONTENT_TYPE,
                            http::HeaderValue::from_static("application/json"),
                        );
                        headers
                    },
                    body: Some(body.to_string().into()),
                })
            })
            .build()
            .start()
            .await;
        let urls: String = ["a", "b", "c"]
            .iter()
            .map(|name| format!("    {name}:\n      url: \"{}/{name}\"\n", subgraphs.url()))
            .collect();
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(format!(
                "supergraph:\n  source: file\n  path: ../bin/router/fixture/tests/override_requires.supergraph.graphql\noverride_subgraph_urls:\n  subgraphs:\n{urls}"
            ))
            .build()
            .start()
            .await;
        let query = r#"
          query($x: Boolean!) {
            first: userInB { id cName }
            second: userInB { id ... @include(if: $x) { cName } }
          }
        "#;
        let variables = sonic_rs::from_str(&json!({ "x": true }).to_string()).unwrap();
        let body: serde_json::Value = serde_json::from_str(
            &router
                .send_graphql_request(query, Some(variables), None)
                .await
                .string_body()
                .await,
        )
        .unwrap();
        let requests = subgraphs.get_requests_log("c").unwrap_or_default();
        assert_eq!(requests.len(), 1, "{body}");
        let errors = body["errors"].as_array().expect("errors");
        // messages are masked, the paths tell them apart
        let whole = errors.iter().find(|e| e.get("path").is_none());
        let at = errors.iter().find(|e| e.get("path").is_some());
        let (at, whole) = (
            at.expect("the entity's error"),
            whole.expect("the alias's error"),
        );
        // the alias's entity went to one place: the error is there, its alias says the same
        let place = at["path"][0].as_str().unwrap();
        assert_eq!(at["extensions"]["affectedPath"], place, "{body}");
        let other = if place == "first" { "second" } else { "first" };
        assert_eq!(whole["extensions"]["affectedPath"], other, "{body}");
    }
}
