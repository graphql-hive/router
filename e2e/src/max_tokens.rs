#[cfg(test)]
mod max_tokens_e2e_tests {
    use crate::testkit::{ClientResponseExt, TestRouter, TestSubgraphs};

    static QUERY: &str = r#"
        query {
            me {
                id
            }
        }
    "#;

    #[ntex::test]
    async fn does_not_reject_an_operation_below_token_limit() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
            supergraph:
                source: file
                path: ./supergraph.graphql
            limits:
                max_tokens:
                    n: 100
            "#,
            )
            .build()
            .start()
            .await;

        let res = router.send_graphql_request(QUERY, None, None).await;

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "me": {
              "id": "1"
            }
          }
        }
        "#);
    }

    #[ntex::test]
    async fn rejects_an_operation_exceeding_token_limit() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
            supergraph:
                source: file
                path: ./supergraph.graphql
            limits:
                max_tokens:
                    n: 4
            "#,
            )
            .build()
            .start()
            .await;

        let res = router.send_graphql_request(QUERY, None, None).await;

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "errors": [
            {
              "message": "Token limit exceeded.",
              "locations": [
                {
                  "line": 4,
                  "column": 17
                }
              ],
              "extensions": {
                "code": "TOKEN_LIMIT_EXCEEDED"
              }
            }
          ]
        }
        "#);
    }

    /// The location after a tab counts it as 8 columns, like the validation errors do
    #[ntex::test]
    async fn token_limit_location_counts_a_tab_as_8_columns() {
        use sonic_rs::JsonValueTrait;
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                limits:
                    max_tokens:
                        n: 1
                "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{\tme { id } }", None, None)
            .await;
        let body = res.json_body().await;
        assert_eq!(
            body["errors"][0]["extensions"]["code"].as_str(),
            Some("TOKEN_LIMIT_EXCEEDED")
        );
        assert_eq!(body["errors"][0]["locations"][0]["line"].as_u64(), Some(1));
        assert_eq!(
            body["errors"][0]["locations"][0]["column"].as_u64(),
            Some(10)
        );
    }
}
