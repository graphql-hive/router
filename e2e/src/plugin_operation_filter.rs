#[cfg(test)]
mod plugin_operation_filter_e2e_tests {
    use crate::testkit::{ClientResponseExt, TestRouter, TestSubgraphs};
    use hive_router::{
        async_trait,
        graphql_tools::validation::utils::ValidationError,
        plugins::{
            hooks::{
                on_graphql_analysis::{
                    OnGraphqlAnalysisHookPayload, OnGraphqlAnalysisHookResult, Selection,
                },
                on_graphql_validation::{
                    OnGraphQLValidationStartHookPayload, OnGraphQLValidationStartHookResult,
                },
                on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
            },
            plugin_trait::{RouterPlugin, StartHookPayload},
        },
        GraphQLError,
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

        // the router's own rules still come first
        let unknown = router
            .send_graphql_request("{ topProducts(first: 9) { nope } }", None, None)
            .await
            .json_body()
            .await;
        let message = unknown["errors"][0]["message"].as_str().unwrap();
        assert!(message.contains("nope"), "{unknown}");
    }
}
