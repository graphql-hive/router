#[cfg(test)]
mod semantic_introspection_e2e_tests {
    use sonic_rs::{json, JsonContainerTrait, JsonValueTrait};

    use crate::testkit::{ClientResponseExt, TestRouter, TestSubgraphs};

    const ENABLED: &str = r#"
        semantic_introspection:
          enabled: true
    "#;

    #[ntex::test]
    async fn search_finds_fields_with_paths_and_cursors() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(ENABLED)
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"{
                  __search(query: "reviews of a product", first: 3) {
                    coordinate
                    score
                    cursor
                    pathsToRoot
                    definition {
                      __typename
                      ... on __Field { fieldName: name type { kind ofType { name } } }
                      ... on __Type { typeName: name kind }
                    }
                  }
                }"#,
                None,
                None,
            )
            .await;
        let body = res.json_body().await;
        let results = body["data"]["__search"].as_array().unwrap();
        assert_eq!(results.len(), 3, "{body}");

        let top = &results[0];
        assert_eq!(top["coordinate"], "Product.reviews", "{body}");
        assert_eq!(top["score"], 1.0);
        assert_eq!(top["definition"]["__typename"], "__Field");
        assert_eq!(top["definition"]["fieldName"], "reviews");
        // the __Type fragment doesn't apply to a field
        assert!(top["definition"].get("kind").is_none(), "{body}");
        assert_eq!(
            top["pathsToRoot"],
            json!([["Query.topProducts", "Product.reviews"]])
        );

        // the next page starts after the cursor
        let cursor = results[0]["cursor"].as_str().unwrap().to_string();
        let res = router
            .send_graphql_request(
                r#"query($after: String) {
                  __search(query: "reviews of a product", first: 2, after: $after) { coordinate }
                }"#,
                Some(json!({ "after": cursor })),
                None,
            )
            .await;
        let body = res.json_body().await;
        assert_eq!(
            body["data"]["__search"][0]["coordinate"], results[1]["coordinate"],
            "{body}"
        );

        // minScore keeps only the close ones
        let res = router
            .send_graphql_request(
                r#"{ __search(query: "reviews of a product", minScore: 0.99) { score } }"#,
                None,
                None,
            )
            .await;
        let body = res.json_body().await;
        for result in body["data"]["__search"].as_array().unwrap().iter() {
            assert!(result["score"].as_f64().unwrap() >= 0.99, "{body}");
        }
    }

    #[ntex::test]
    async fn definitions_by_coordinate() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(ENABLED)
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"{
                  __definitions(coordinates: ["User", "Query.user", "Query.user(id:)", "Nope", "@skip"]) {
                    __typename
                    ... on __Type { typeName: name kind }
                    ... on __Field { fieldName: name }
                    ... on __InputValue { inputName: name type { kind } }
                    ... on __Directive { directiveName: name }
                  }
                }"#,
                None,
                None,
            )
            .await;
        let body = res.json_body().await;
        assert_eq!(
            body["data"]["__definitions"],
            json!([
                { "__typename": "__Type", "typeName": "User", "kind": "OBJECT" },
                { "__typename": "__Field", "fieldName": "user" },
                { "__typename": "__InputValue", "inputName": "id", "type": { "kind": "NON_NULL" } },
                { "__typename": "__Directive", "directiveName": "skip" }
            ]),
            "{body}"
        );
    }

    /// The union's members selected through named fragments, not inline ones.
    #[ntex::test]
    async fn named_fragments_on_definitions() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(ENABLED)
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"
                query {
                  __definitions(coordinates: ["User", "Query.user"]) { ...Def }
                  __search(query: "reviews of a product", first: 1) {
                    coordinate
                    definition { ...FieldName }
                  }
                }
                fragment Def on __SchemaDefinition {
                  __typename
                  ...TypeName
                  ...FieldName
                }
                fragment TypeName on __Type { typeName: name kind }
                fragment FieldName on __Field { fieldName: name }
                "#,
                None,
                None,
            )
            .await;
        let body = res.json_body().await;
        assert_eq!(
            body["data"]["__definitions"],
            json!([
                { "__typename": "__Type", "typeName": "User", "kind": "OBJECT" },
                { "__typename": "__Field", "fieldName": "user" }
            ]),
            "{body}"
        );
        assert_eq!(
            body["data"]["__search"][0]["definition"],
            json!({ "fieldName": "reviews" }),
            "{body}"
        );
    }

    /// The projection picks a union member's fragment by `__typename`, so a fragment has to work
    /// without the query asking for `__typename`, and it must not show up when not asked for.
    #[ntex::test]
    async fn fragments_without_typename() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(ENABLED)
            .build()
            .start()
            .await;
        let cases = [
            (
                r#"{ __search(query: "reviews of a product", first: 1) { definition { ... on __Field { fieldName: name } } } }"#,
                json!({ "__search": [{ "definition": { "fieldName": "reviews" } }] }),
            ),
            (
                r#"{ __definitions(coordinates: ["Query.user"]) { ... on __Field { fieldName: name } } }"#,
                json!({ "__definitions": [{ "fieldName": "user" }] }),
            ),
            (
                r#"{ __definitions(coordinates: ["User"]) { t: __typename ... on __Type { typeName: name } } }"#,
                json!({ "__definitions": [{ "t": "__Type", "typeName": "User" }] }),
            ),
        ];
        for (query, expected) in cases {
            let body = router
                .send_graphql_request(query, None, None)
                .await
                .json_body()
                .await;
            assert_eq!(body["data"], expected, "{query}: {body}");
        }
    }

    #[ntex::test]
    async fn off_by_default() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(r#"{ __search(query: "user") { coordinate } }"#, None, None)
            .await;
        let body = res.json_body().await;
        assert!(
            body.get("data").is_none() || body["data"].is_null(),
            "{body}"
        );
        assert!(
            body["errors"][0]["message"]
                .as_str()
                .unwrap()
                .contains("__search"),
            "{body}"
        );
    }
}
