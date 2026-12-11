//! A mutation runs its fields one after another, and stops once one of them makes `data` `null`:
//! a non-null field that fails, or a non-null field under it that does. The fields after it
//! don't run, the way a GraphQL server running the whole operation leaves them. Each operation
//! reads `isExpensive` from `b`, so `a` gets a request per field: in one request `a` would stop
//! on its own.
#[cfg(test)]
mod mutation_stops_on_null_e2e_tests {
    use bytes::Bytes;
    use serde_json::{json, Value};

    use crate::testkit::{
        ClientResponseExt, RequestLike, ResponseLike, Started, TestRouter, TestSubgraphs,
    };

    /// `a` fails `create` and `createMaybe` for the name "taken", and returns the name as the
    /// product's id otherwise. `b` fails `isExpensive`, non-null, for the product "nobudget".
    fn subgraphs(request: RequestLike) -> Option<ResponseLike> {
        let body = String::from_utf8_lossy(request.body.as_deref()?).to_string();
        let id = ["taken", "nobudget", "silent"]
            .into_iter()
            .find(|name| body.contains(name))
            .unwrap_or("lamp");
        let response = match request.path.as_str() {
            "/a" if body.contains("createMaybe(") && id == "taken" => json!({
                "data": { "createMaybe": null },
                "errors": [{ "message": "create failed", "path": ["createMaybe"] }]
            }),
            // breaks the schema: a null for a non-null field, and no error
            "/a" if body.contains("create(") && id == "silent" => {
                json!({ "data": { "create": null } })
            }
            "/a" if body.contains("create(") && id == "taken" => json!({
                "data": null,
                "errors": [{ "message": "create failed", "path": ["create"] }]
            }),
            // one request can hold a few fields, each gets its value
            "/a" => {
                let product = json!({ "__typename": "Product", "id": id });
                let mut data = serde_json::Map::new();
                if body.contains("createMaybe(") {
                    data.insert("createMaybe".into(), product.clone());
                }
                if body.contains("create(") {
                    data.insert("create".into(), product);
                }
                if body.contains("again") {
                    data.insert("again".into(), json!(63));
                } else if body.contains("multiply") {
                    data.insert("double".into(), json!(42));
                }
                json!({ "data": data })
            }
            "/b" if id == "nobudget" => json!({
                "data": { "_entities": [{ "__typename": "Product", "isExpensive": null }] },
                "errors": [{ "message": "no price", "path": ["_entities", 0, "isExpensive"] }]
            }),
            "/b" => json!({
                "data": { "_entities": [{ "__typename": "Product", "isExpensive": true }] }
            }),
            _ => return None,
        };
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
            body: Some(Bytes::from(response.to_string())),
        })
    }

    struct Setup {
        subgraphs: TestSubgraphs<Started>,
        router: TestRouter<Started>,
    }

    async fn start() -> Setup {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(subgraphs)
            .build()
            .start()
            .await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                "supergraph:\n  source: file\n  path: ../bin/router/fixture/tests/mutation-stops-on-null.supergraph.graphql\n",
            )
            .build()
            .start()
            .await;
        Setup { subgraphs, router }
    }

    impl Setup {
        async fn send(&self, query: &str) -> Value {
            self.send_with(query, json!({})).await
        }

        async fn send_with(&self, query: &str, variables: Value) -> Value {
            let variables = sonic_rs::from_str(&variables.to_string()).unwrap();
            let response = self
                .router
                .send_graphql_request(query, Some(variables), None)
                .await;
            serde_json::from_str(&response.string_body().await).unwrap()
        }

        /// How many requests to `a` ran `create`, not `createMaybe`.
        fn created(&self) -> usize {
            self.subgraphs
                .get_requests_log("a")
                .unwrap_or_default()
                .iter()
                .filter(|request| {
                    request.body.as_deref().is_some_and(|body| {
                        let body = String::from_utf8_lossy(body);
                        body.contains("create") && !body.contains("createMaybe")
                    })
                })
                .count()
        }

        /// How many requests to `a` ran `multiply`.
        fn multiplied(&self) -> usize {
            self.subgraphs
                .get_requests_log("a")
                .unwrap_or_default()
                .iter()
                .filter(|request| {
                    request
                        .body
                        .as_deref()
                        .is_some_and(|body| String::from_utf8_lossy(body).contains("multiply"))
                })
                .count()
        }
    }

    #[ntex::test]
    /// `create` is non-null and fails, so `data` is `null` and `multiply` never runs.
    async fn failing_non_null_field_stops_the_fields_after_it() {
        let setup = start().await;
        let response = setup
            .send(
                r#"mutation { create(name: "taken") { id isExpensive } double: multiply(by: 2) }"#,
            )
            .await;
        assert_eq!(response["data"], Value::Null, "{response}");
        assert!(response["errors"].is_array(), "{response}");
        assert_eq!(setup.multiplied(), 0);
    }

    #[ntex::test]
    /// `create` works, but `isExpensive` from `b` is non-null and fails, and that makes `create`
    /// and then `data` `null`. `multiply` never runs.
    async fn failing_non_null_field_from_another_subgraph_stops_the_fields_after_it() {
        let setup = start().await;
        let response = setup
            .send(
                r#"mutation { create(name: "nobudget") { id isExpensive } double: multiply(by: 2) }"#,
            )
            .await;
        assert_eq!(response["data"], Value::Null, "{response}");
        assert!(response["errors"].is_array(), "{response}");
        assert_eq!(setup.multiplied(), 0);
    }

    #[ntex::test]
    /// `createMaybe` is nullable, its error stops there, so `multiply` still runs.
    async fn failing_nullable_field_lets_the_fields_after_it_run() {
        let setup = start().await;
        let response = setup
            .send(r#"mutation { createMaybe(name: "taken") { id isExpensive } double: multiply(by: 2) }"#)
            .await;
        assert_eq!(
            response["data"],
            json!({ "createMaybe": null, "double": 42 }),
            "{response}"
        );
        assert_eq!(setup.multiplied(), 1);
    }

    #[ntex::test]
    /// A field before the failing one has run already, only the ones after it are left out.
    async fn fields_before_the_failing_one_still_ran() {
        let setup = start().await;
        let response = setup
            .send(
                r#"mutation { double: multiply(by: 2) create(name: "taken") { id isExpensive } again: multiply(by: 3) }"#,
            )
            .await;
        assert_eq!(response["data"], Value::Null, "{response}");
        assert_eq!(setup.multiplied(), 1);
    }

    #[ntex::test]
    /// With `$a` off, `create` runs after `multiply`, and the request for it before `multiply` is
    /// never sent. A field in a request that wasn't sent hasn't run, so it doesn't make `data`
    /// `null`, even after `createMaybe`'s error: `multiply` and `create` both run.
    async fn field_in_a_request_that_was_not_sent_has_not_run() {
        let setup = start().await;
        let response = setup
            .send_with(
                r#"mutation($a: Boolean!) {
                  createMaybe(name: "taken") { id isExpensive }
                  create(name: "x") @include(if: $a) { id isExpensive }
                  double: multiply(by: 2)
                  create(name: "x") { id isExpensive }
                }"#,
                json!({ "a": false }),
            )
            .await;
        assert_eq!(
            response["data"],
            json!({
                "createMaybe": null,
                "double": 42,
                "create": { "id": "lamp", "isExpensive": true }
            }),
            "{response}"
        );
        assert_eq!(setup.multiplied(), 1);
        assert_eq!(setup.created(), 1);
    }

    #[ntex::test]
    /// Without errors every field runs, in order.
    async fn every_field_runs_without_errors() {
        let setup = start().await;
        let response = setup
            .send(r#"mutation { create(name: "lamp") { id isExpensive } double: multiply(by: 2) }"#)
            .await;
        assert_eq!(
            response,
            json!({ "data": { "create": { "id": "lamp", "isExpensive": true }, "double": 42 } })
        );
        assert_eq!(setup.multiplied(), 1);
    }

    #[ntex::test]
    /// `create` comes back `null` with no error: the subgraph broke its schema, no field
    /// failed, so `multiply` still runs.
    async fn null_without_an_error_lets_the_fields_after_it_run() {
        let setup = start().await;
        let response = setup
            .send(
                r#"mutation { create(name: "silent") { id isExpensive } double: multiply(by: 2) }"#,
            )
            .await;
        assert_eq!(setup.multiplied(), 1, "{response}");
    }
}
