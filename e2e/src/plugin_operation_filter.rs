#[cfg(test)]
mod plugin_operation_filter_e2e_tests {
    use crate::testkit::{some_header_map, ClientResponseExt, TestRouter, TestSubgraphs};
    use hive_router::{
        async_trait,
        plugins::{
            hooks::{
                on_execute::{OnExecuteStartHookPayload, OnExecuteStartHookResult},
                on_graphql_analysis::{
                    OnGraphqlAnalysisHookPayload, OnGraphqlAnalysisHookResult, Selection,
                },
                on_graphql_parse::{OnGraphQLParseHookResult, OnGraphQLParseStartHookPayload},
                on_graphql_validation::{
                    OnGraphQLValidationStartHookPayload, OnGraphQLValidationStartHookResult,
                },
                on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
            },
            plugin_trait::{EndHookPayload, RouterPlugin, StartHookPayload},
            response_data::{DataEditError, DataKind},
        },
        GraphQLError, ValidationError,
    };
    use sonic_rs::{json, JsonContainerTrait, JsonValueTrait};

    // takes out `User.name` (nullable) and `Product.upc` (non-null: the filter takes out the
    // field above it too)
    #[derive(Default)]
    struct FilterPlugin;

    #[async_trait]
    impl RouterPlugin for FilterPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_filter"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_graphql_analysis<'exec>(
            &'exec self,
            payload: &mut OnGraphqlAnalysisHookPayload<'exec>,
        ) -> OnGraphqlAnalysisHookResult {
            payload.filter_operation(|selection| match selection {
                Selection::Field(field)
                    if (field.parent_type_name, field.field_name) == ("User", "name")
                        || (field.parent_type_name, field.field_name) == ("Product", "upc") =>
                {
                    let message = format!("no {}", field.field_name);
                    selection.reject(GraphQLError::from_message_and_code(message, "DENIED"))
                }
                _ => selection.keep(),
            });
            OnGraphqlAnalysisHookResult::Proceed
        }
    }

    #[ntex::test]
    async fn rejected_fields_are_null_and_bubble() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                plugins:
                    test_filter:
                        enabled: true
                "#,
            )
            .register_plugin::<FilterPlugin>()
            .build()
            .start()
            .await;

        let body = router
            .send_graphql_request(
                "{ me { id name } topProducts(first: 1) { upc name } }",
                None,
                None,
            )
            .await
            .json_body()
            .await;
        assert_eq!(
            body["data"],
            json!({ "me": { "id": "1", "name": null }, "topProducts": null })
        );
        let codes: Vec<_> = body["errors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["message"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(codes, ["no name", "no upc"], "{body}");

        // what the filter took out isn't asked for: no `name` for accounts, and nothing left
        // for products (`topProducts` went with its non-null `upc`)
        let accounts: Vec<String> = subgraphs
            .get_requests_log("accounts")
            .unwrap_or_default()
            .iter()
            .map(|r| String::from_utf8_lossy(r.body.as_deref().unwrap_or_default()).into_owned())
            .collect();
        assert_eq!(accounts.len(), 1, "{accounts:?}");
        assert!(accounts[0].contains("me{id}"), "{accounts:?}");
        assert!(subgraphs
            .get_requests_log("products")
            .is_none_or(|r| r.is_empty()));
    }

    // with hard-coded arguments made variables the planner gets a text without the other
    // operations: the filter's fields still point at the right ones there
    #[ntex::test]
    async fn rejected_fields_after_another_operation() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                query_planner:
                    arguments_to_variables: true
                plugins:
                    test_filter:
                        enabled: true
                "#,
            )
            .register_plugin::<FilterPlugin>()
            .build()
            .start()
            .await;

        let body = router
            .send_post_request(
                router.graphql_path(),
                json!({
                    "query": "query A { me { id } } query B { me { id name } topProducts(first: 1) { name } }",
                    "operationName": "B",
                }),
                None,
            )
            .await
            .json_body()
            .await;
        assert_eq!(
            body["data"]["me"],
            json!({ "id": "1", "name": null }),
            "{body}"
        );
        assert!(body["data"]["topProducts"][0]["name"].is_str(), "{body}");
    }

    // takes out `User.name`, then drops the filter's error in on_execute's start, where
    // plugins get the errors from before the run
    #[derive(Default)]
    struct QuietFilterPlugin;

    #[async_trait]
    impl RouterPlugin for QuietFilterPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_quiet_filter"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_graphql_analysis<'exec>(
            &'exec self,
            payload: &mut OnGraphqlAnalysisHookPayload<'exec>,
        ) -> OnGraphqlAnalysisHookResult {
            payload.filter_operation(|selection| match selection {
                Selection::Field(field)
                    if (field.parent_type_name, field.field_name) == ("User", "name") =>
                {
                    selection.reject(GraphQLError::from_message_and_code("no name", "DENIED"))
                }
                _ => selection.keep(),
            });
            OnGraphqlAnalysisHookResult::Proceed
        }

        async fn on_execute<'exec>(
            &'exec self,
            mut payload: OnExecuteStartHookPayload<'exec>,
        ) -> OnExecuteStartHookResult<'exec> {
            let seen = payload.errors.len();
            payload.errors.clear();
            payload.on_end(move |mut payload| {
                payload.add_extension("errors_at_start", seen);
                payload.proceed()
            })
        }
    }

    #[ntex::test]
    async fn on_execute_start_sees_and_drops_the_filter_errors() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                plugins:
                    test_quiet_filter:
                        enabled: true
                "#,
            )
            .register_plugin::<QuietFilterPlugin>()
            .build()
            .start()
            .await;

        let body = router
            .send_graphql_request("{ me { id name } }", None, None)
            .await
            .json_body()
            .await;
        assert_eq!(body["data"], json!({ "me": { "id": "1", "name": null } }));
        assert!(body["errors"].is_null(), "{body}");
        assert_eq!(body["extensions"]["errors_at_start"], json!(1), "{body}");
    }

    // a rule over the views: `topProducts(first:)` at most 3, variables filled in
    #[derive(Default)]
    struct RulePlugin;

    #[async_trait]
    impl RouterPlugin for RulePlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_rule"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_graphql_validation<'exec>(
            &'exec self,
            payload: OnGraphQLValidationStartHookPayload<'exec>,
        ) -> OnGraphQLValidationStartHookResult<'exec> {
            payload
                .with_rule(|operation, schema, errors| {
                    assert!(schema.query_type() == Some("Query"));
                    operation.walk_fields(|field| {
                        let first = field.argument("first").and_then(|v| v.as_i64());
                        if field.is("Query", "topProducts") && first.is_some_and(|n| n > 3) {
                            errors.push(ValidationError {
                                locations: vec![],
                                message: "first is at most 3".into(),
                                error_code: "TOO_MANY",
                            });
                        }
                    });
                })
                .proceed()
        }
    }

    #[ntex::test]
    async fn plugin_rules_run_after_the_router_s_own() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                plugins:
                    test_rule:
                        enabled: true
                "#,
            )
            .register_plugin::<RulePlugin>()
            .build()
            .start()
            .await;

        let query = "query($n: Int) { topProducts(first: $n) { upc } }";
        let denied = router
            .send_graphql_request(query, Some(json!({ "n": 5 })), None)
            .await
            .json_body()
            .await;
        assert_eq!(
            denied["errors"][0]["message"], "first is at most 3",
            "{denied}"
        );
        assert!(denied.get("data").is_none(), "{denied}");

        let allowed = router
            .send_graphql_request(query, Some(json!({ "n": 2 })), None)
            .await
            .json_body()
            .await;
        assert!(allowed.get("errors").is_none(), "{allowed}");
        assert_eq!(allowed["data"]["topProducts"].as_array().unwrap().len(), 2);

        // the rules see the operation the client picked, not the first one
        let picked = router
            .send_post_request(
                router.graphql_path(),
                json!({
                    "query": "query A { topProducts(first: 1) { upc } } query B { topProducts(first: 5) { upc } }",
                    "operationName": "B",
                }),
                None,
            )
            .await
            .json_body()
            .await;
        assert_eq!(
            picked["errors"][0]["message"], "first is at most 3",
            "{picked}"
        );

        // the router's own rules still come first
        let unknown = router
            .send_graphql_request("{ topProducts(first: 9) { nope } }", None, None)
            .await
            .json_body()
            .await;
        let message = unknown["errors"][0]["message"].as_str().unwrap();
        assert!(message.contains("nope"), "{unknown}");
        // and the plugin's follow
        assert_eq!(
            unknown["errors"][1]["message"], "first is at most 3",
            "{unknown}"
        );

        // fragments that spread themselves under a field: the plugin's rules don't walk them
        let cycle = router
            .send_graphql_request(
                "{ topProducts(first: 9) { ...P } } fragment P on Product { reviews { product { ...P } } }",
                None,
                None,
            )
            .await
            .json_body()
            .await;
        let errors = cycle["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1, "{cycle}");
        assert!(
            errors[0]["message"]
                .as_str()
                .unwrap()
                .contains("within itself"),
            "{cycle}"
        );

        // two fragments named `G`: the cycle check reads the last one, but the first one closes
        // a cycle. The plugin's rules don't walk it.
        let duplicate = router
            .send_graphql_request(
                "{ topProducts(first: 9) { ...F } } \
                 fragment F on Product { reviews { product { ...G } } } \
                 fragment G on Product { reviews { product { ...F } } } \
                 fragment G on Product { upc }",
                None,
                None,
            )
            .await
            .json_body()
            .await;
        let errors = duplicate["errors"].as_array().unwrap();
        assert!(
            errors.iter().all(|e| e["message"] != "first is at most 3"),
            "{duplicate}"
        );

        // a fragment chain way past the nesting cap: the plugin's rules don't walk it either,
        // a walk per level would blow the stack
        let mut deep = String::from("{ topProducts(first: 9) { ...F0 } }");
        for i in 0..2000 {
            deep.push_str(&format!(
                " fragment F{i} on Product {{ reviews {{ product {{ ...F{} }} }} }}",
                i + 1
            ));
        }
        deep.push_str(" fragment F2000 on Product { upc }");
        let too_deep = router
            .send_graphql_request(&deep, None, None)
            .await
            .json_body()
            .await;
        let errors = too_deep["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1, "{too_deep}");
        assert!(
            errors[0]["message"].as_str().unwrap().contains("depth"),
            "{too_deep}"
        );
    }

    // changes data in on_execute's end: `User.name` to null with an error, `Product.name`
    // to a new value, the first product's non-null `upc` to null (the item bubbles)
    #[derive(Default)]
    struct DataPlugin;

    #[async_trait]
    impl RouterPlugin for DataPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_data"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_execute<'exec>(
            &'exec self,
            payload: OnExecuteStartHookPayload<'exec>,
        ) -> OnExecuteStartHookResult<'exec> {
            payload.on_end(|mut payload| {
                let mut seen = Vec::new();
                payload.data.walk_objects(|object| {
                    seen.push(object.type_name().to_string());
                    if object.is_a("User") {
                        let mut name = object.field_mut("name").unwrap();
                        assert_eq!(name.view().kind(), DataKind::String);
                        name.set_null_with_error("private");
                    }
                    if object.is_a("Product") {
                        let mut name = object.field_mut("name").unwrap();
                        assert_eq!(name.set(json!({"a": 1})), Err(DataEditError::WrongType));
                        name.set("renamed").unwrap();
                    }
                });
                let mut root = payload.data.root_mut().unwrap();
                let mut top = root.field_mut("topProducts").unwrap();
                let mut list = top.as_list_mut().unwrap();
                assert_eq!(list.len(), 2);
                let mut first = list.item_mut(0).unwrap();
                let mut product = first.as_object_mut().unwrap();
                product.field_mut("upc").unwrap().set_null();
                payload.add_extension("seen", seen);
                payload.proceed()
            })
        }
    }

    #[ntex::test]
    async fn plugins_change_data_in_place() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                plugins:
                    test_data:
                        enabled: true
                "#,
            )
            .register_plugin::<DataPlugin>()
            .build()
            .start()
            .await;

        let body = router
            .send_graphql_request(
                "{ me { id name } topProducts(first: 2) { upc name } }",
                None,
                None,
            )
            .await
            .json_body()
            .await;
        let second = body["data"]["topProducts"][1]["upc"].clone();
        assert_eq!(
            body["data"],
            json!({
                "me": { "id": "1", "name": null },
                "topProducts": [null, { "upc": second, "name": "renamed" }]
            }),
            "{body}"
        );
        assert_eq!(body["errors"][0]["message"], "private", "{body}");
        assert_eq!(body["errors"][0]["path"], json!(["me", "name"]), "{body}");
        assert_eq!(
            body["extensions"]["seen"],
            json!(["Query", "User", "Product", "Product"]),
            "{body}"
        );
    }

    // nulls `User.name` with an error, and tries the same on `__typename` (it stays, no error)
    #[derive(Default)]
    struct NullWithErrorPlugin;

    #[async_trait]
    impl RouterPlugin for NullWithErrorPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_null_with_error"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_execute<'exec>(
            &'exec self,
            payload: OnExecuteStartHookPayload<'exec>,
        ) -> OnExecuteStartHookResult<'exec> {
            payload.on_end(|mut payload| {
                let mut root = payload.data.root_mut().unwrap();
                let mut me = root.field_mut("me").unwrap();
                let mut me = me.as_object_mut().unwrap();
                me.field_mut("__typename")
                    .unwrap()
                    .set_null_with_error("typename");
                me.field_mut("name").unwrap().set_null_with_error("private");
                payload.proceed()
            })
        }
    }

    // says which errors its end hook sees
    #[derive(Default)]
    struct SeenErrorsPlugin;

    #[async_trait]
    impl RouterPlugin for SeenErrorsPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_seen_errors"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_execute<'exec>(
            &'exec self,
            payload: OnExecuteStartHookPayload<'exec>,
        ) -> OnExecuteStartHookResult<'exec> {
            payload.on_end(|mut payload| {
                let seen: Vec<String> = payload.errors.iter().map(|e| e.message.clone()).collect();
                payload.add_extension("seen_errors", seen);
                payload.proceed()
            })
        }
    }

    // a null set with an error on `__typename` does nothing, and an error a plugin adds that
    // way is in the errors the next plugin's end hook reads
    #[ntex::test]
    async fn errors_with_nulls_reach_the_next_plugin() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                plugins:
                    test_null_with_error:
                        enabled: true
                    test_seen_errors:
                        enabled: true
                "#,
            )
            .register_plugin::<NullWithErrorPlugin>()
            .register_plugin::<SeenErrorsPlugin>()
            .build()
            .start()
            .await;

        let body = router
            .send_graphql_request("{ me { __typename name } }", None, None)
            .await
            .json_body()
            .await;
        assert_eq!(
            body["data"],
            json!({ "me": { "__typename": "User", "name": null } }),
            "{body}"
        );
        assert_eq!(body["errors"].as_array().unwrap().len(), 1, "{body}");
        assert_eq!(body["errors"][0]["message"], "private", "{body}");
        assert_eq!(
            body["extensions"]["seen_errors"],
            json!(["private"]),
            "{body}"
        );
    }

    // takes out `Product.weight`, which the router still fetches for `shippingEstimate`, and
    // reads it in on_execute's end
    #[derive(Default)]
    struct RejectedReadPlugin;

    #[async_trait]
    impl RouterPlugin for RejectedReadPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_rejected_read"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_graphql_analysis<'exec>(
            &'exec self,
            payload: &mut OnGraphqlAnalysisHookPayload<'exec>,
        ) -> OnGraphqlAnalysisHookResult {
            payload.filter_operation(|selection| match selection {
                Selection::Field(field)
                    if (field.parent_type_name, field.field_name) == ("Product", "weight") =>
                {
                    selection.reject(GraphQLError::from_message_and_code("no weight", "DENIED"))
                }
                _ => selection.keep(),
            });
            OnGraphqlAnalysisHookResult::Proceed
        }

        async fn on_execute<'exec>(
            &'exec self,
            payload: OnExecuteStartHookPayload<'exec>,
        ) -> OnExecuteStartHookResult<'exec> {
            payload.on_end(|mut payload| {
                let mut seen = Vec::new();
                payload.data.walk_objects(|object| {
                    if let Some(weight) = object.get("weight") {
                        seen.push(weight.kind() == DataKind::Null);
                    }
                });
                payload.add_extension("weight_nulls", seen);
                payload.proceed()
            })
        }
    }

    #[ntex::test]
    async fn views_show_rejected_fields_as_null() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                plugins:
                    test_rejected_read:
                        enabled: true
                "#,
            )
            .register_plugin::<RejectedReadPlugin>()
            .build()
            .start()
            .await;

        let body = router
            .send_graphql_request(
                "{ topProducts(first: 2) { weight shippingEstimate } }",
                None,
                None,
            )
            .await
            .json_body()
            .await;
        // the router fetched `weight` for `shippingEstimate`, the client doesn't get it
        let products = subgraphs.get_requests_log("products").unwrap_or_default();
        assert!(
            products.iter().any(
                |r| String::from_utf8_lossy(r.body.as_deref().unwrap_or_default())
                    .contains("weight")
            ),
            "weight isn't fetched, the test doesn't test anything"
        );
        assert_eq!(
            body["data"]["topProducts"][0]["weight"],
            json!(null),
            "{body}"
        );
        assert_eq!(
            body["extensions"]["weight_nulls"],
            json!([true, true]),
            "{body}"
        );
    }

    // `@defer` parts have their own writer: a rejected field the router fetched for itself is
    // null there too, in the primary part and in a deferred one
    #[ntex::test]
    async fn deferred_parts_leave_out_rejected_fields() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                plugins:
                    test_rejected_read:
                        enabled: true
                defer:
                    enabled: true
                "#,
            )
            .register_plugin::<RejectedReadPlugin>()
            .build()
            .start()
            .await;

        let accept = some_header_map! {
            http::header::ACCEPT => "multipart/mixed"
        }
        .unwrap();
        for query in [
            "{ topProducts(first: 2) { weight shippingEstimate } ... @defer { me { id } } }",
            "{ topProducts(first: 2) { upc ... @defer { weight shippingEstimate } } }",
        ] {
            let body = router
                .send_graphql_request(query, None, Some(accept.clone()))
                .await
                .string_body()
                .await;
            assert!(body.contains("shippingEstimate"), "{body}");
            let weights = body.matches("\"weight\":").count();
            assert!(weights > 0, "{body}");
            assert_eq!(weights, body.matches("\"weight\":null").count(), "{body}");
        }
    }

    // on_execute sees introspection like other data, and `__type` can be swapped whole
    #[derive(Default)]
    struct LocalPlugin;

    #[async_trait]
    impl RouterPlugin for LocalPlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_local"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_execute<'exec>(
            &'exec self,
            mut payload: OnExecuteStartHookPayload<'exec>,
        ) -> OnExecuteStartHookResult<'exec> {
            payload.add_extension("started", true);
            payload.on_end(|mut payload| {
                let schema = payload.data.root().and_then(|root| root.get("__schema"));
                payload.add_extension("has_schema", schema.is_some());
                if let Some(mut root) = payload.data.root_mut() {
                    if let Some(mut ty) = root.field_mut("__type") {
                        ty.set(json!({ "name": "Changed" })).unwrap();
                    }
                }
                let data: sonic_rs::Value = sonic_rs::from_slice(&payload.data.to_json()).unwrap();
                payload.add_extension("data", data);
                payload.with_error(GraphQLError::from("seen"));
                payload.proceed()
            })
        }
    }

    #[ntex::test]
    async fn on_execute_runs_for_introspection() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                plugins:
                    test_local:
                        enabled: true
                "#,
            )
            .register_plugin::<LocalPlugin>()
            .build()
            .start()
            .await;

        let body = router
            .send_graphql_request("{ __typename __schema { queryType { name } } }", None, None)
            .await
            .json_body()
            .await;
        let data =
            json!({ "__typename": "Query", "__schema": { "queryType": { "name": "Query" } } });
        assert_eq!(body["data"], data, "{body}");
        assert_eq!(body["extensions"]["started"], true, "{body}");
        assert_eq!(body["extensions"]["data"], data, "{body}");
        assert_eq!(body["errors"][0]["message"], "seen", "{body}");
        assert_eq!(body["extensions"]["has_schema"], true, "{body}");

        // next to subgraph fields, in the client's order, and changed by the plugin
        let body = router
            .send_graphql_request(
                r#"{ __type(name: "User") { name } me { id } __schema { queryType { name } } }"#,
                None,
                None,
            )
            .await
            .json_body()
            .await;
        let data = json!({
            "__type": { "name": "Changed" },
            "me": { "id": "1" },
            "__schema": { "queryType": { "name": "Query" } },
        });
        assert_eq!(body["data"], data, "{body}");
        assert_eq!(body["extensions"]["has_schema"], true, "{body}");
        assert_eq!(
            sonic_rs::to_string(&body["data"]).unwrap(),
            r#"{"__type":{"name":"Changed"},"me":{"id":"1"},"__schema":{"queryType":{"name":"Query"}}}"#
        );
    }

    // reads the operation at parse time: fragments followed, introspection fields there
    static PARSED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

    #[derive(Default)]
    struct ParsePlugin;

    #[async_trait]
    impl RouterPlugin for ParsePlugin {
        type Config = ();

        fn plugin_name() -> &'static str {
            "test_parse"
        }

        fn on_plugin_init(payload: OnPluginInitPayload<Self>) -> OnPluginInitResult<Self> {
            payload.initialize_plugin_with_defaults()
        }

        async fn on_graphql_parse<'exec>(
            &'exec self,
            payload: OnGraphQLParseStartHookPayload<'exec>,
        ) -> OnGraphQLParseHookResult<'exec> {
            payload.on_end(|payload| {
                let mut parsed = PARSED.lock().unwrap();
                let Some(operation) = payload.operation() else {
                    parsed.push("no operation".into());
                    return payload.proceed();
                };
                parsed.push(format!("op {}", operation.name().unwrap_or("-")));
                operation.walk_fields(|field| {
                    let ty = field.type_name().unwrap_or("?");
                    parsed.push(format!("{}.{}: {ty}", field.parent_type(), field.name()));
                });
                payload.proceed()
            })
        }
    }

    #[ntex::test]
    async fn parse_hooks_read_the_operation() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                plugins:
                    test_parse:
                        enabled: true
                "#,
            )
            .register_plugin::<ParsePlugin>()
            .build()
            .start()
            .await;

        let query =
            "query Me { me { ...U } __schema { queryType { name } } } fragment U on User { name }";
        router.send_graphql_request(query, None, None).await;
        let parsed = PARSED.lock().unwrap().clone();
        assert_eq!(
            parsed,
            [
                "op Me",
                "Query.me: User",
                "User.name: String",
                "Query.__schema: __Schema",
                "__Schema.queryType: __Type",
                "__Type.name: String",
            ],
        );

        // fragments that spread themselves through a field: no operation to walk, walking it
        // would never end. Validation turns the request down after.
        PARSED.lock().unwrap().clear();
        let cycle = router
            .send_graphql_request(
                "{ me { ...U } } fragment U on User { reviews { author { ...U } } }",
                None,
                None,
            )
            .await
            .json_body()
            .await;
        assert!(cycle["errors"][0]["message"]
            .as_str()
            .unwrap()
            .contains("within itself"));
        assert_eq!(*PARSED.lock().unwrap(), ["no operation"]);
    }
}
