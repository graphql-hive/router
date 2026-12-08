#[cfg(test)]
mod plugin_operation_filter_e2e_tests {
    use crate::testkit::{ClientResponseExt, TestRouter, TestSubgraphs};
    use hive_router::{
        async_trait,
        plugins::{
            hooks::{
                on_graphql_analysis::{
                    OnGraphqlAnalysisHookPayload, OnGraphqlAnalysisHookResult, Selection,
                },
                on_plugin_init::{OnPluginInitPayload, OnPluginInitResult},
            },
            plugin_trait::RouterPlugin,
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
}
