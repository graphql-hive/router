#[cfg(test)]
mod conditional_directives_e2e_tests {
    // These tests ensure the behavior when a selection has both @skip and @include directives.
    // The expected behavior is;
    // 1. If @skip(if: $skip) is true, the selection should be skipped regardless of the @include directive.
    // 2. If @skip(if: $skip) is false, the selection should be included only if @include(if: $include) is true.
    // 3. If both @skip(if: $skip) and @include(if: $include) are false, the selection should be skipped.
    // 4. If both @skip(if: $skip) and @include(if: $include) are true, the selection should be skipped.

    use sonic_rs::{pointer, JsonValueTrait};

    use crate::testkit::{ClientResponseExt, RequestLike, Started, TestRouter, TestSubgraphs};

    async fn build_router_with_supergraph() -> (TestSubgraphs<Started>, TestRouter<Started>) {
        let subgraphs = TestSubgraphs::builder().build().start().await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: supergraph.graphql
                  "#,
            )
            .build()
            .start()
            .await;
        (subgraphs, router)
    }

    fn check_response_includes_product_name(json_body: sonic_rs::Value, expected_included: bool) {
        let product_name =
            json_body.pointer(&pointer!["data", "me", "reviews", 0, "product", "name",]);
        if expected_included {
            assert!(
                product_name.is_some(),
                "Expected product name to be included, but it was not. Response body: {}",
                json_body
            );
        } else {
            assert!(
                product_name.is_none(),
                "Expected product name to be skipped, but it was included. Response body: {}",
                json_body
            );
        }
    }

    async fn run_test_with_variables(
        query: &str,
        variables: sonic_rs::Value,
        assert_response: impl FnOnce(sonic_rs::Value),
    ) {
        let (_subgraphs, router) = build_router_with_supergraph().await;
        let res = router
            .send_graphql_request(query, Some(variables), None)
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        let json_body = res.json_body().await;
        let data = json_body.pointer(&pointer!["data"]);
        assert!(
            data.is_some_and(|value| value.is_object()),
            "Expected response.data to be an object. Response body: {}",
            json_body
        );
        let errors = json_body.pointer(&pointer!["errors"]);
        assert!(
            errors.is_none_or(|value| value.is_null()),
            "Expected response.errors to be null or missing. Response body: {}",
            json_body
        );

        assert_response(json_body);
    }

    async fn run_test(query: &str, skip: bool, include: bool, expected_included: bool) {
        run_test_with_variables(
            query,
            sonic_rs::json!({
                "include": include,
                "skip": skip,
            }),
            |json_body| check_response_includes_product_name(json_body, expected_included),
        )
        .await;
    }

    const DUPLICATE_FIELD_PROJECTION_QUERY: &str = r#"
        query($showConditionalInStock: Boolean!, $showAliasedShipping: Boolean!) {
            me {
                reviews {
                    author {
                        reviews {
                            product {
                                upc
                                inStock
                                inStock @include(if: $showConditionalInStock)
                                shippingEstimate
                                aliasedShippingEstimate: shippingEstimate @include(if: $showAliasedShipping)
                            }
                        }
                    }
                }
            }
        }
    "#;

    fn check_duplicate_field_projection_response(json_body: sonic_rs::Value) {
        let product = json_body
            .pointer(&pointer![
                "data", "me", "reviews", 0, "author", "reviews", 0, "product"
            ])
            .expect("expected nested product in response");

        let in_stock = product.pointer(&pointer!["inStock"]);
        assert!(
            in_stock.is_some(),
            "Expected unconditional inStock to be present. Response body: {}",
            json_body
        );

        let shipping_estimate = product.pointer(&pointer!["shippingEstimate"]);
        assert!(
            shipping_estimate.is_some(),
            "Expected unconditional shippingEstimate to be present. Response body: {}",
            json_body
        );

        let aliased_shipping_estimate = product.pointer(&pointer!["aliasedShippingEstimate"]);
        assert!(
            aliased_shipping_estimate.is_some(),
            "Expected conditional aliasedShippingEstimate to be present. Response body: {}",
            json_body
        );
    }

    fn check_skipped_parent_branch_does_not_leak_nested_fields_response(
        json_body: sonic_rs::Value,
    ) {
        let nested_review = json_body
            .pointer(&pointer![
                "data", "me", "reviews", 0, "author", "reviews", 0
            ])
            .expect("expected nested review in response");

        assert!(
            nested_review.pointer(&pointer!["id"]).is_some(),
            "Expected active author.reviews branch to include id. Response body: {}",
            json_body
        );

        assert!(
            nested_review.pointer(&pointer!["product", "upc"]).is_some(),
            "Expected active author.reviews branch to include product.upc. Response body: {}",
            json_body
        );

        assert!(
            nested_review.pointer(&pointer!["leakedBody"]).is_none(),
            "Expected leakedBody from skipped parent branch to be absent. Response body: {}",
            json_body
        );
    }

    fn check_skipped_inline_fragment_does_not_leak_into_nested_author_response(
        json_body: sonic_rs::Value,
    ) {
        let author = json_body
            .pointer(&pointer!["data", "me", "reviews", 0, "a7_author"])
            .expect("expected nested author in response");

        assert!(
            author.pointer(&pointer!["a8_id"]).is_some(),
            "Expected active branch to include a8_id. Response body: {}",
            json_body
        );
        assert!(
            author.pointer(&pointer!["name"]).is_some(),
            "Expected active branch to include name. Response body: {}",
            json_body
        );
        assert!(
            author.pointer(&pointer!["username"]).is_some(),
            "Expected active branch to include username. Response body: {}",
            json_body
        );
        assert!(
            author.pointer(&pointer!["__typename"]).is_some(),
            "Expected active branch to include __typename. Response body: {}",
            json_body
        );

        assert!(
            author.pointer(&pointer!["a9_name"]).is_none(),
            "Expected skipped fragment field a9_name to be absent. Response body: {}",
            json_body
        );
        assert!(
            author.pointer(&pointer!["birthday"]).is_none(),
            "Expected skipped fragment field birthday to be absent. Response body: {}",
            json_body
        );
        assert!(
            author.pointer(&pointer!["id"]).is_none(),
            "Expected skipped fragment field id to be absent. Response body: {}",
            json_body
        );
        assert!(
            author.pointer(&pointer!["reviews"]).is_none(),
            "Expected skipped fragment field reviews to be absent. Response body: {}",
            json_body
        );
    }

    fn check_runtime_empty_nested_review_selection_preserves_object_shape(
        json_body: sonic_rs::Value,
    ) {
        let nested_review = json_body
            .pointer(&pointer![
                "data",
                "topProducts",
                0,
                "reviews",
                0,
                "author",
                "reviews",
                0
            ])
            .expect("expected nested review in response");

        assert!(
            nested_review.is_object(),
            "Expected runtime-empty nested review item to remain an object. Response body: {}",
            json_body
        );
        assert_eq!(
            nested_review.to_string(),
            "{}",
            "Expected runtime-empty nested review item to be an empty object. Response body: {}",
            json_body
        );
    }

    fn first_subgraph_query(requests: &[RequestLike]) -> String {
        let request = requests
            .first()
            .expect("expected at least one subgraph request");
        let body = request
            .body
            .as_ref()
            .expect("expected subgraph request body");
        let payload: sonic_rs::Value =
            sonic_rs::from_slice(body).expect("failed to parse subgraph request body as JSON");

        payload
            .pointer(&pointer!["query"])
            .and_then(|value| value.as_str())
            .expect("expected subgraph request payload to include a query string")
            .to_string()
    }

    const FIELD_CONDITIONS_SKIP_THEN_INCLUDE_QUERY: &'static str = r#"
        query($skip: Boolean!, $include: Boolean!) {
            me {
                name
                reviews {
                    product {
                        upc
                        name @skip(if: $skip) @include(if: $include)
                    }
                }
            }
        }
    "#;

    const SKIPPED_PARENT_BRANCH_DOES_NOT_LEAK_NESTED_FIELDS_QUERY: &str = r#"
        query($skipAuthor: Boolean!, $includeAuthor: Boolean!) {
            me {
                reviews {
                    author @skip(if: $skipAuthor) @include(if: $includeAuthor) {
                        reviews {
                            leakedBody: body
                        }
                    }
                    author {
                        reviews {
                            id
                            product {
                                upc
                            }
                        }
                    }
                }
            }
        }
    "#;

    const EMPTY_COMPOSITE_SELECTION_QUERY: &str = r#"
        query($skipUsers: Boolean!) {
            users @skip(if: $skipUsers) {
                __typename
                reviews {
                    hiddenBody: body @skip(if: false) @include(if: false)
                }
            }
        }
    "#;

    const SKIPPED_INLINE_FRAGMENT_DOES_NOT_LEAK_INTO_NESTED_AUTHOR_QUERY: &str = r#"
        query {
            me {
                reviews {
                    a7_author: author {
                        a8_id: id
                        ... on User @skip(if: true) @include(if: true) {
                            username
                            birthday
                            a9_name: name
                            id
                            reviews {
                                __typename
                            }
                        }
                        name
                        __typename
                        username
                    }
                }
            }
        }
    "#;

    const SKIPPED_FRAGMENT_SPREAD_DOES_NOT_LEAK_INTO_NESTED_AUTHOR_QUERY: &str = r#"
        query {
            me {
                reviews {
                    a7_author: author {
                        a8_id: id
                        ...SkippedUserFields @skip(if: true) @include(if: true)
                        name
                        __typename
                        username
                    }
                }
            }
        }

        fragment SkippedUserFields on User {
            username
            birthday
            a9_name: name
            id
            reviews {
                __typename
            }
        }
    "#;

    const RUNTIME_EMPTY_NESTED_REVIEW_SELECTION_PRESERVES_OBJECT_SHAPE_QUERY: &str = r#"
        query($skipId: Boolean!, $includeId: Boolean!) {
            topProducts(first: 1) {
                reviews {
                    author {
                        reviews {
                            hiddenId: id @skip(if: $skipId) @include(if: $includeId)
                        }
                    }
                }
            }
        }
    "#;

    const FIELD_CONDITIONS_INCLUDE_THEN_SKIP_QUERY: &'static str = r#"
        query($skip: Boolean!, $include: Boolean!) {
            me {
                name
                reviews {
                    product {
                        upc
                        name @include(if: $include) @skip(if: $skip)
                    }
                }
            }
        }
    "#;

    const INLINE_FRAGMENT_CONDITIONS_SKIP_THEN_INCLUDE_QUERY: &'static str = r#"
        query($skip: Boolean!, $include: Boolean!) {
            me {
                name
                reviews {
                    product {
                        upc
                        ... on Product @skip(if: $skip) @include(if: $include) {
                            name
                        }
                    }
                }
            }
        }
    "#;

    const INLINE_FRAGMENT_CONDITIONS_INCLUDE_THEN_SKIP_QUERY: &'static str = r#"
        query($skip: Boolean!, $include: Boolean!) {
            me {
                name
                reviews {
                    product {
                        upc
                        ... on Product @include(if: $include) @skip(if: $skip) {
                            name
                        }
                    }
                }
            }
        }
    "#;

    // comments and commas inside the directives change nothing
    const FIELD_CONDITIONS_WITH_COMMENTS_QUERY: &str = r#"
        query($skip: Boolean!, $include: Boolean!) {
            me {
                reviews {
                    product {
                        upc
                        name @skip(if: # why
                            $skip,) @include(, if: # why
                            $include)
                    }
                }
            }
        }
    "#;

    #[ntex::test]
    async fn field_conditions_with_comments_include() {
        run_test(FIELD_CONDITIONS_WITH_COMMENTS_QUERY, false, true, true).await;
    }
    #[ntex::test]
    async fn field_conditions_with_comments_skip() {
        run_test(FIELD_CONDITIONS_WITH_COMMENTS_QUERY, true, true, false).await;
    }

    // If skip: true, the selection should be skipped regardless of the include value
    #[ntex::test]
    async fn field_skip_true_and_include_true() {
        run_test(FIELD_CONDITIONS_SKIP_THEN_INCLUDE_QUERY, true, true, false).await;
    }
    #[ntex::test]
    async fn field_skip_true_and_include_false() {
        run_test(FIELD_CONDITIONS_SKIP_THEN_INCLUDE_QUERY, true, false, false).await;
    }

    // If skip: false, the selection should be included only if include: true
    #[ntex::test]
    async fn field_skip_false_and_include_true() {
        run_test(FIELD_CONDITIONS_SKIP_THEN_INCLUDE_QUERY, false, true, true).await;
    }
    #[ntex::test]
    async fn field_skip_false_and_include_false() {
        run_test(
            FIELD_CONDITIONS_SKIP_THEN_INCLUDE_QUERY,
            false,
            false,
            false,
        )
        .await;
    }

    // Make sure the order of directives does not matter
    // So this time, `@include` comes before `@skip`, but the behavior should be the same as the previous 4 tests
    #[ntex::test]
    async fn field_include_then_skip_skip_true_and_include_true() {
        // In this case, `@skip` is true, so the selection should be skipped regardless of the `@include` value
        run_test(FIELD_CONDITIONS_INCLUDE_THEN_SKIP_QUERY, true, true, false).await;
    }
    #[ntex::test]
    async fn field_include_then_skip_skip_true_and_include_false() {
        // In this case, `@skip` is true, so the selection should be skipped regardless of the `@include` value
        run_test(FIELD_CONDITIONS_INCLUDE_THEN_SKIP_QUERY, true, false, false).await;
    }
    #[ntex::test]
    async fn field_include_then_skip_skip_false_and_include_true() {
        // In this case, `@skip` is false and `@include` is true, so the selection should be included
        run_test(FIELD_CONDITIONS_INCLUDE_THEN_SKIP_QUERY, false, true, true).await;
    }
    #[ntex::test]
    async fn field_include_then_skip_skip_false_and_include_false() {
        // In this case, `@skip` is false but `@include` is also false, so the selection should be skipped
        run_test(
            FIELD_CONDITIONS_INCLUDE_THEN_SKIP_QUERY,
            false,
            false,
            false,
        )
        .await;
    }

    // If skip: true, the selection should be skipped regardless of the include value
    #[ntex::test]
    async fn inline_fragment_skip_true_and_include_true() {
        // In this case, `@skip` is true, so the selection should be skipped regardless of the `@include` value
        run_test(
            INLINE_FRAGMENT_CONDITIONS_SKIP_THEN_INCLUDE_QUERY,
            true,
            true,
            false,
        )
        .await;
    }
    #[ntex::test]
    async fn inline_fragment_skip_true_and_include_false() {
        // In this case, `@skip` is true, so the selection should be skipped regardless of the `@include` value
        run_test(
            INLINE_FRAGMENT_CONDITIONS_SKIP_THEN_INCLUDE_QUERY,
            true,
            false,
            false,
        )
        .await;
    }
    // If skip: false, the selection should be included only if include: true
    #[ntex::test]
    async fn inline_fragment_skip_false_and_include_true() {
        // In this case, `@skip` is false and `@include` is true, so the selection should be included
        run_test(
            INLINE_FRAGMENT_CONDITIONS_SKIP_THEN_INCLUDE_QUERY,
            false,
            true,
            true,
        )
        .await;
    }
    #[ntex::test]
    async fn inline_fragment_skip_false_and_include_false() {
        // In this case, `@skip` is false but `@include` is also false, so the selection should be skipped
        run_test(
            INLINE_FRAGMENT_CONDITIONS_SKIP_THEN_INCLUDE_QUERY,
            false,
            false,
            false,
        )
        .await;
    }

    // Make sure the order of directives does not matter
    // So this time, `@include` comes before `@skip`, but the behavior should be the same as the previous 4 tests
    #[ntex::test]
    async fn inline_fragment_include_then_skip_skip_true_and_include_true() {
        run_test(
            INLINE_FRAGMENT_CONDITIONS_INCLUDE_THEN_SKIP_QUERY,
            true,
            true,
            false,
        )
        .await;
    }
    #[ntex::test]
    async fn inline_fragment_include_then_skip_skip_true_and_include_false() {
        run_test(
            INLINE_FRAGMENT_CONDITIONS_INCLUDE_THEN_SKIP_QUERY,
            true,
            false,
            false,
        )
        .await;
    }
    #[ntex::test]
    async fn inline_fragment_include_then_skip_skip_false_and_include_true() {
        run_test(
            INLINE_FRAGMENT_CONDITIONS_INCLUDE_THEN_SKIP_QUERY,
            false,
            true,
            true,
        )
        .await;
    }
    #[ntex::test]
    async fn inline_fragment_include_then_skip_skip_false_and_include_false() {
        run_test(
            INLINE_FRAGMENT_CONDITIONS_INCLUDE_THEN_SKIP_QUERY,
            false,
            false,
            false,
        )
        .await;
    }

    #[ntex::test]
    async fn duplicate_field_projection_preserves_unconditional_fields() {
        run_test_with_variables(
            DUPLICATE_FIELD_PROJECTION_QUERY,
            sonic_rs::json!({
                "showConditionalInStock": false,
                "showAliasedShipping": true,
            }),
            check_duplicate_field_projection_response,
        )
        .await;
    }

    #[ntex::test]
    async fn skipped_parent_branch_does_not_leak_nested_fields_into_merged_projection() {
        run_test_with_variables(
            SKIPPED_PARENT_BRANCH_DOES_NOT_LEAK_NESTED_FIELDS_QUERY,
            sonic_rs::json!({
                "skipAuthor": true,
                "includeAuthor": true,
            }),
            check_skipped_parent_branch_does_not_leak_nested_fields_response,
        )
        .await;
    }

    #[ntex::test]
    async fn skipped_inline_fragment_does_not_leak_fields_into_nested_author_projection() {
        run_test_with_variables(
            SKIPPED_INLINE_FRAGMENT_DOES_NOT_LEAK_INTO_NESTED_AUTHOR_QUERY,
            sonic_rs::json!({}),
            check_skipped_inline_fragment_does_not_leak_into_nested_author_response,
        )
        .await;
    }

    #[ntex::test]
    async fn skipped_fragment_spread_does_not_leak_fields_into_nested_author_projection() {
        run_test_with_variables(
            SKIPPED_FRAGMENT_SPREAD_DOES_NOT_LEAK_INTO_NESTED_AUTHOR_QUERY,
            sonic_rs::json!({}),
            check_skipped_inline_fragment_does_not_leak_into_nested_author_response,
        )
        .await;
    }

    #[ntex::test]
    async fn runtime_empty_nested_review_selection_preserves_object_shape() {
        run_test_with_variables(
            RUNTIME_EMPTY_NESTED_REVIEW_SELECTION_PRESERVES_OBJECT_SHAPE_QUERY,
            sonic_rs::json!({
                "skipId": true,
                "includeId": true,
            }),
            check_runtime_empty_nested_review_selection_preserves_object_shape,
        )
        .await;
    }

    #[ntex::test]
    async fn empty_composite_selection_preserves_response_shape_with_structural_typename() {
        let (subgraphs, router) = build_router_with_supergraph().await;

        let res = router
            .send_graphql_request(
                EMPTY_COMPOSITE_SELECTION_QUERY,
                Some(sonic_rs::json!({
                    "skipUsers": false,
                })),
                None,
            )
            .await;

        assert!(res.status().is_success(), "Expected 200 OK");

        let json_body = res.json_body().await;
        assert!(
            json_body
                .pointer(&pointer!["errors"])
                .is_none_or(|value| value.is_null()),
            "Expected response.errors to be null or missing. Response body: {}",
            json_body
        );

        let first_user = json_body
            .pointer(&pointer!["data", "users", 0])
            .expect("expected at least one user in response");
        let first_review = first_user
            .pointer(&pointer!["reviews"])
            .and_then(|value| value.get(0))
            .expect("expected at least one review in response");

        assert!(
            first_review.is_object(),
            "Expected review item to be an object. Response body: {}",
            json_body
        );
        assert_eq!(
            first_review.to_string(),
            "{}",
            "Expected review item to be an empty object. Response body: {}",
            json_body
        );

        let reviews_requests = subgraphs
            .get_requests_log("reviews")
            .expect("expected requests sent to reviews subgraph");
        let reviews_query = first_subgraph_query(&reviews_requests);

        assert!(
            reviews_query.contains("reviews{__typename}")
                || reviews_query.contains("reviews {__typename}")
                || reviews_query.contains("reviews{ __typename }")
                || reviews_query.contains("reviews { __typename }"),
            "Expected reviews subgraph fetch to include structural __typename. Subgraph query: {}",
            reviews_query
        );
    }

    #[ntex::test]
    async fn nothing_is_fetched_when_conditions_contradict() {
        for a in [true, false] {
            let (subgraphs, router) = build_router_with_supergraph().await;
            let res = router
                .send_graphql_request(
                    r#"
                    query ($a: Boolean!) {
                      me @include(if: $a) @skip(if: $a) {
                        name
                      }
                    }
                    "#,
                    Some(sonic_rs::json!({ "a": a })),
                    None,
                )
                .await;
            assert!(res.status().is_success(), "Expected 200 OK");
            assert_eq!(res.json_body().await.to_string(), r#"{"data":{}}"#);
            assert!(subgraphs
                .get_requests_log("accounts")
                .is_none_or(|log| log.is_empty()));
        }
    }
}

#[cfg(test)]
mod repeated_mutation_field_e2e_tests {
    use crate::testkit::mock_subgraphs::mock_subgraphs;
    use crate::testkit::{ClientResponseExt, TestRouter, TestSubgraphs};
    use serde_json::json;

    const QUERY: &str = r#"mutation ($a0: Boolean!, $b0: Boolean!, $a1: Boolean!, $b1: Boolean!) {
      create: addProduct(input: { name: "new", price: 1 }) @include(if: $a0) @skip(if: $b0) { name }
      c0: add(num: 0)
      create: addProduct(input: { name: "new", price: 1 }) @include(if: $a1) @skip(if: $b1) { price }
      c1: add(num: 1)
      create: addProduct(input: { name: "new", price: 1 }) { id }
    }"#;

    /// The response and the variables of each request `a` got
    async fn run(variables: sonic_rs::Value) -> (String, Vec<serde_json::Value>) {
        let mocks = mock_subgraphs(json!({
            "a": { "mutation": { "addProduct": { "id": "p1", "name": "new", "price": 1 } } },
            "c": { "mutation": { "add": 1 } }
        }));
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mocks)
            .build()
            .start()
            .await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: supergraph-mutations.graphql
                  "#,
            )
            .build()
            .start()
            .await;
        let res = router
            .send_graphql_request(QUERY, Some(variables), None)
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        let body = res.json_body_string_pretty().await;
        let sent = subgraphs
            .get_requests_log("a")
            .unwrap_or_default()
            .iter()
            .map(|r| {
                let body: serde_json::Value =
                    serde_json::from_slice(r.body.as_ref().expect("a body")).unwrap();
                body["variables"].clone()
            })
            .collect();
        (body, sent)
    }

    /// The last `create` runs when the earlier ones are off, on the router's own `$__none_k`
    /// that the client doesn't send: it's still costed
    #[ntex::test]
    async fn last_selection_is_costed_when_every_earlier_one_is_off() {
        let mocks = mock_subgraphs(json!({
            "a": { "mutation": { "addProduct": { "id": "p1", "name": "new", "price": 1 } } },
            "c": { "mutation": { "add": 1 } }
        }));
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mocks)
            .build()
            .start()
            .await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: supergraph-mutations.graphql
                  demand_control:
                    enabled: true
                    operation_cost:
                      max: 100000
                      mode: measure
                      expose_headers:
                        estimated: true
                        actual: true
                    subgraphs_budget:
                      mode: measure
                    actual_cost_mode: by_subgraph
                  "#,
            )
            .build()
            .start()
            .await;
        let res = router
            .send_graphql_request(
                QUERY,
                Some(sonic_rs::json!({ "a0": true, "b0": true, "a1": false, "b1": false })),
                None,
            )
            .await;
        let cost = res.cost_header("x-cost-estimated");
        assert_eq!(res.cost_header("x-cost-actual"), Some(2));
        // three mutation requests (`c0`, `c1`, the last `create`) at 10 each, and the
        // `create` field with its input object
        assert_eq!(cost, Some(32));
    }

    /// Entity fetches whose `@defer` conditions are off are still costed: their guarded
    /// fields cost on the router's own `$__none_k`, that the client doesn't send
    #[ntex::test]
    async fn entity_aliases_with_conditions_are_costed_with_router_vars() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: supergraph-cost-weight.graphql
                  defer:
                    enabled: true
                  demand_control:
                    enabled: true
                    operation_cost:
                      max: 100000
                      mode: measure
                      expose_headers:
                        estimated: true
                    subgraphs_budget:
                      mode: measure
                  "#,
            )
            .build()
            .start()
            .await;
        let plain_query = "{ topProducts { upc inStock reviews { body } } }";
        let deferred_query = "query($d1: Boolean!, $d2: Boolean!) { topProducts { upc ... @defer(if: $d1) { inStock } ... @defer(if: $d2) { reviews { body } } } }";
        let plain = router.send_graphql_request(plain_query, None, None).await;
        let vars = Some(sonic_rs::json!({ "d1": false, "d2": false }));
        let deferred = router
            .send_graphql_request(deferred_query, vars, None)
            .await;
        let plain = plain.cost_header("x-cost-estimated");
        assert!(plain.unwrap() >= 100, "weight is part of the plain cost");
        assert_eq!(deferred.cost_header("x-cost-estimated"), plain);
    }

    /// `$d` not sent or null defers, like the run reads it: the estimate prices the deferred
    /// copy (its own `_entities` fetch of the reviews), not the inline one
    #[ntex::test]
    async fn defer_if_missing_or_null_is_costed_as_deferred() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: supergraph-cost-weight.graphql
                  defer:
                    enabled: true
                  demand_control:
                    enabled: true
                    operation_cost:
                      max: 100000
                      mode: measure
                      expose_headers:
                        estimated: true
                    default_list_size:
                      all: 10
                    subgraphs_budget:
                      mode: measure
                  "#,
            )
            .build()
            .start()
            .await;
        let query =
            "query($d: Boolean) { topProducts { reviews { ... @defer(if: $d) { body } } } }";
        let mut accept = http::HeaderMap::new();
        accept.insert(http::header::ACCEPT, "multipart/mixed".parse().unwrap());
        let mut costs = Vec::new();
        for vars in [
            sonic_rs::json!({ "d": true }),
            sonic_rs::json!({ "d": false }),
            sonic_rs::json!({}),
            sonic_rs::json!({ "d": null }),
        ] {
            let res = router
                .send_graphql_request(query, Some(vars), Some(accept.clone()))
                .await;
            costs.push(res.cost_header("x-cost-estimated"));
        }
        // the deferred copy's own fetch: 10 more reviews
        assert_eq!(costs[..2], [Some(130), Some(120)]);
        assert_eq!(costs[2], costs[0], "not sent defers");
        assert_eq!(costs[3], costs[0], "null defers");
    }

    /// Both earlier `create`s are off: the last one goes on its own, and the router tells `a`
    /// that each earlier one is off (`$__none_k`)
    #[ntex::test]
    async fn last_selection_runs_when_every_earlier_one_is_off() {
        let (body, sent) = run(sonic_rs::json!({
            "a0": true, "b0": true, "a1": false, "b1": false
        }))
        .await;
        insta::assert_snapshot!(body, @r#"
        {
          "data": {
            "c0": 1,
            "c1": 1,
            "create": {
              "id": "p1"
            }
          }
        }
        "#);
        insta::assert_snapshot!(serde_json::to_string(&sent).unwrap(), @r#"[{"_v0":{"name":"new","price":1},"__none_0":true,"__none_1":true}]"#);
    }

    /// The first `create` is on: it runs there, with the last one's `id` in it, and the last
    /// selection doesn't run again
    #[ntex::test]
    async fn first_selection_on_takes_the_last_ones_fields() {
        let (body, sent) = run(sonic_rs::json!({
            "a0": true, "b0": false, "a1": true, "b1": false
        }))
        .await;
        insta::assert_snapshot!(body, @r#"
        {
          "data": {
            "create": {
              "name": "new",
              "price": 1,
              "id": "p1"
            },
            "c0": 1,
            "c1": 1
          }
        }
        "#);
        insta::assert_snapshot!(serde_json::to_string(&sent).unwrap(), @r#"[{"a0":true,"b0":false,"a1":true,"b1":false,"_v0":{"name":"new","price":1}}]"#);
    }
}
