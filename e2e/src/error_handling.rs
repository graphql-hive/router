#[cfg(test)]
mod error_handling_e2e_tests {
    use crate::testkit::{
        coprocessor::TestCoprocessor, ClientResponseExt, ResponseLike, TestRouter, TestSubgraphs,
    };

    #[ntex::test]
    async fn should_continue_execution_when_a_subgraph_is_down() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let subgraphs_url = subgraphs.url();

        let router = TestRouter::builder()
            // we dont set subgraphs avoiding the port change in the supergrph.
            // we want this because we are here testing the overrides
            // .with_subgraphs(&subgraphs)
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: supergraph.graphql
                  error_masking:
                    all:
                      enabled: false
                  override_subgraph_urls:
                    subgraphs:
                      accounts:
                        url: "{subgraphs_url}/accounts"
                      reviews:
                        url: "{subgraphs_url}/reviews"
                      products:
                        url: "http://0.0.0.0:1000/products"
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ me { reviews { id product { upc name } } } }", None, None)
            .await;

        assert!(res.status().is_success(), "Expected 200 OK");

        // Router cannot fetch `name` field from `products` subgraph because it's down,
        // but it should still return the rest of the data from `accounts` subgraph.
        insta::assert_snapshot!(
            res.json_body_string_pretty().await,
            @r###"
        {
          "data": {
            "me": {
              "reviews": [
                {
                  "id": "1",
                  "product": {
                    "upc": "1",
                    "name": null
                  }
                },
                {
                  "id": "2",
                  "product": {
                    "upc": "1",
                    "name": null
                  }
                }
              ]
            }
          },
          "errors": [
            {
              "message": "Failed to send request to subgraph: client error (Connect)",
              "extensions": {
                "code": "SUBREQUEST_HTTP_ERROR",
                "service": "products",
                "affectedPath": "me.reviews.@.product"
              }
            }
          ]
        }
        "###
        );

        assert_eq!(
            subgraphs
                .get_requests_log("accounts")
                .expect("expected requests sent to accounts subgraph")
                .len(),
            1,
            "expected 1 request to accounts subgraph"
        );
    }

    // Subgraph returns non-200, with a valid GraphQL body, and also a custom subgraph error in `errors`
    /// A key written with escapes is the key it spells: `"na\u006de"` is `name`
    #[ntex::test]
    async fn escaped_key_in_a_subgraph_response_is_read() {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(|req| {
                if req.path != "/products" {
                    return None;
                }
                let mut headers = http::HeaderMap::new();
                headers.insert(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/json"),
                );
                Some(ResponseLike::new(
                    axum::http::StatusCode::OK,
                    Some(
                        r#"{"data":{"topProducts":[{"upc":"1","na\u006de":"Table"}]}}"#.to_string(),
                    ),
                    Some(headers),
                ))
            })
            .build()
            .start()
            .await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ topProducts { upc name } }", None, None)
            .await;

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "topProducts": [
              {
                "upc": "1",
                "name": "Table"
              }
            ]
          }
        }
        "#);
    }

    /// A `code` that isn't a string costs neither the `data` nor the error, on a root and on an
    /// entity fetch, and is in the response once
    #[ntex::test]
    async fn non_string_error_code_keeps_the_response() {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(|req| {
                let body = match req.path.as_str() {
                    "/accounts" => {
                        r#"{"data":{"me":{"__typename":"User","id":"1","name":"Uri"}},"errors":[{"message":"root","extensions":{"code":3002}}]}"#
                    }
                    "/reviews" => {
                        r#"{"data":{"_entities":[{"reviews":[{"id":"1"}]}]},"errors":[{"message":"entity","path":["_entities",0,"reviews"],"extensions":{"code":{"id":7},"service":9}}]}"#
                    }
                    _ => return None,
                };
                let mut headers = http::HeaderMap::new();
                headers.insert(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/json"),
                );
                Some(ResponseLike::new(
                    axum::http::StatusCode::OK,
                    Some(body.to_string()),
                    Some(headers),
                ))
            })
            .build()
            .start()
            .await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                  source: file
                  path: supergraph.graphql
                error_masking:
                  all:
                    enabled: false
                "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ me { name reviews { id } } }", None, None)
            .await;

        insta::assert_snapshot!(res.string_body().await, @r#"{"data":{"me":{"name":"Uri","reviews":[{"id":"1"}]}},"errors":[{"message":"root","extensions":{"service":"accounts","code":3002}},{"message":"entity","path":["me","reviews"],"extensions":{"affectedPath":"me","code":{"id":7},"service":9}}]}"#);
    }

    /// An entity error with a path, in an operation with `@include` and no `@defer`, is placed
    /// where its entity is (this used to panic the worker)
    #[ntex::test]
    async fn entity_error_path_under_a_condition_is_placed() {
        use sonic_rs::{JsonContainerTrait, JsonValueTrait};
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(|req| {
                if req.path != "/products" {
                    return None;
                }
                let mut headers = http::HeaderMap::new();
                headers.insert(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/json"),
                );
                Some(ResponseLike::new(
                    axum::http::StatusCode::OK,
                    Some(
                        r#"{"data":{"_entities":[null]},"errors":[{"message":"boom","path":["_entities",0]}]}"#
                            .to_string(),
                    ),
                    Some(headers),
                ))
            })
            .build()
            .start()
            .await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                "query($on: Boolean!) { me { reviews { id product @include(if: $on) { upc name } } } }",
                Some(sonic_rs::json!({ "on": true })),
                None,
            )
            .await;

        assert!(res.status().is_success(), "Expected 200 OK");
        let body = res.json_body().await;
        let errors = body["errors"].as_array().expect("errors");
        assert!(
            errors.iter().any(|e| e["path"][0].as_str() == Some("me")),
            "expected the entity error placed under `me`: {errors:?}"
        );
    }

    #[ntex::test]
    async fn should_report_error_when_subgraph_responds_with_non_200_and_custom_error() {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(|req| {
                if req.path != "/products" {
                    return None;
                }
                let mut headers = http::HeaderMap::new();
                headers.insert(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/json"),
                );
                Some(ResponseLike::new(
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    Some(
                        r#"{"errors":[{"message":"Internal server error from products"}]}"#
                            .to_string(),
                    ),
                    Some(headers),
                ))
            })
            .build()
            .start()
            .await;
        let subgraphs_url = subgraphs.url();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: supergraph.graphql
                  error_masking:
                    all:
                      enabled: false
                  override_subgraph_urls:
                    subgraphs:
                      accounts:
                        url: "{subgraphs_url}/accounts"
                      reviews:
                        url: "{subgraphs_url}/reviews"
                      products:
                        url: "{subgraphs_url}/products"
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ me { reviews { id product { upc name } } } }", None, None)
            .await;

        assert!(res.status().is_success(), "Expected 200 OK");

        // The subgraph's own error is propagated AND a `SUBREQUEST_HTTP_ERROR`
        // carrying the HTTP status is injected, while partial data is kept.
        insta::assert_snapshot!(
            res.json_body_string_pretty().await,
            @r#"
        {
          "data": {
            "me": {
              "reviews": [
                {
                  "id": "1",
                  "product": {
                    "upc": "1",
                    "name": null
                  }
                },
                {
                  "id": "2",
                  "product": {
                    "upc": "1",
                    "name": null
                  }
                }
              ]
            }
          },
          "errors": [
            {
              "message": "Internal server error from products",
              "extensions": {
                "code": "DOWNSTREAM_SERVICE_ERROR",
                "service": "products",
                "affectedPath": "me.reviews.@.product"
              }
            },
            {
              "message": "Subgraph 'products' responded with an invalid HTTP status code '500 Internal Server Error'",
              "extensions": {
                "code": "SUBREQUEST_HTTP_ERROR",
                "service": "products",
                "affectedPath": "me.reviews.@.product",
                "http": {
                  "status": 500
                }
              }
            }
          ]
        }
        "#
        );
    }

    // Subgraph returns non-200, with a valid GraphQL body, no custom errors
    #[ntex::test]
    async fn should_report_error_when_subgraph_responds_with_non_200_no_custom_error() {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(|req| {
                if req.path != "/products" {
                    return None;
                }
                let mut headers = http::HeaderMap::new();
                headers.insert(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/json"),
                );
                Some(ResponseLike::new(
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    Some(r#"{"data": null}"#.to_string()),
                    Some(headers),
                ))
            })
            .build()
            .start()
            .await;
        let subgraphs_url = subgraphs.url();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: supergraph.graphql
                  error_masking:
                    all:
                      enabled: false
                  override_subgraph_urls:
                    subgraphs:
                      accounts:
                        url: "{subgraphs_url}/accounts"
                      reviews:
                        url: "{subgraphs_url}/reviews"
                      products:
                        url: "{subgraphs_url}/products"
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ me { reviews { id product { upc name } } } }", None, None)
            .await;

        assert!(res.status().is_success(), "Expected 200 OK");

        // The subgraph's own error is propagated AND a `SUBREQUEST_HTTP_ERROR`
        // carrying the HTTP status is injected, while partial data is kept.
        insta::assert_snapshot!(
            res.json_body_string_pretty().await,
            @r#"
        {
          "data": {
            "me": {
              "reviews": [
                {
                  "id": "1",
                  "product": {
                    "upc": "1",
                    "name": null
                  }
                },
                {
                  "id": "2",
                  "product": {
                    "upc": "1",
                    "name": null
                  }
                }
              ]
            }
          },
          "errors": [
            {
              "message": "Subgraph returned malformed response",
              "extensions": {
                "code": "SUBREQUEST_MALFORMED_RESPONSE",
                "service": "products",
                "affectedPath": "me.reviews.@.product"
              }
            }
          ]
        }
        "#
        );
    }

    // Subgraph returns non-200, with an invalid GraphQL body
    #[ntex::test]
    async fn should_report_error_when_subgraph_responds_with_non_200_invalid_graphql_body() {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(|req| {
                if req.path != "/products" {
                    return None;
                }
                let mut headers = http::HeaderMap::new();
                headers.insert(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/json"),
                );
                Some(ResponseLike::new(
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    Some(r#"{"error": "oopsi boopsi"}"#.to_string()),
                    Some(headers),
                ))
            })
            .build()
            .start()
            .await;
        let subgraphs_url = subgraphs.url();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: supergraph.graphql
                  error_masking:
                    all:
                      enabled: false
                  override_subgraph_urls:
                    subgraphs:
                      accounts:
                        url: "{subgraphs_url}/accounts"
                      reviews:
                        url: "{subgraphs_url}/reviews"
                      products:
                        url: "{subgraphs_url}/products"
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ me { reviews { id product { upc name } } } }", None, None)
            .await;

        assert!(res.status().is_success(), "Expected 200 OK");

        // The subgraph's own error is propagated AND a `SUBREQUEST_HTTP_ERROR`
        // carrying the HTTP status is injected, while partial data is kept.
        insta::assert_snapshot!(
            res.json_body_string_pretty().await,
            @r#"
        {
          "data": {
            "me": {
              "reviews": [
                {
                  "id": "1",
                  "product": {
                    "upc": "1",
                    "name": null
                  }
                },
                {
                  "id": "2",
                  "product": {
                    "upc": "1",
                    "name": null
                  }
                }
              ]
            }
          },
          "errors": [
            {
              "message": "Subgraph returned malformed response",
              "extensions": {
                "code": "SUBREQUEST_MALFORMED_RESPONSE",
                "service": "products",
                "affectedPath": "me.reviews.@.product"
              }
            }
          ]
        }
        "#
        );
    }

    // Subgraph returns 200, with a invalid GraphQL body
    #[ntex::test]
    async fn should_report_error_when_subgraph_responds_with_200_invalid_graphql_body() {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(|req| {
                if req.path != "/products" {
                    return None;
                }
                let mut headers = http::HeaderMap::new();
                headers.insert(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/json"),
                );
                Some(ResponseLike::new(
                    axum::http::StatusCode::OK,
                    Some(r#"{"error": "oopsi boopsi"}"#.to_string()),
                    Some(headers),
                ))
            })
            .build()
            .start()
            .await;
        let subgraphs_url = subgraphs.url();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: supergraph.graphql
                  error_masking:
                    all:
                      enabled: false
                  override_subgraph_urls:
                    subgraphs:
                      accounts:
                        url: "{subgraphs_url}/accounts"
                      reviews:
                        url: "{subgraphs_url}/reviews"
                      products:
                        url: "{subgraphs_url}/products"
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ me { reviews { id product { upc name } } } }", None, None)
            .await;

        assert!(res.status().is_success(), "Expected 200 OK");

        // The subgraph's own error is propagated AND a `SUBREQUEST_HTTP_ERROR`
        // carrying the HTTP status is injected, while partial data is kept.
        insta::assert_snapshot!(
            res.json_body_string_pretty().await,
            @r#"
        {
          "data": {
            "me": {
              "reviews": [
                {
                  "id": "1",
                  "product": {
                    "upc": "1",
                    "name": null
                  }
                },
                {
                  "id": "2",
                  "product": {
                    "upc": "1",
                    "name": null
                  }
                }
              ]
            }
          },
          "errors": [
            {
              "message": "Subgraph returned malformed response",
              "extensions": {
                "code": "SUBREQUEST_MALFORMED_RESPONSE",
                "service": "products",
                "affectedPath": "me.reviews.@.product"
              }
            }
          ]
        }
        "#
        );
    }

    // `errors` that aren't a list of errors fail the body, data and all
    #[ntex::test]
    async fn should_report_error_when_subgraph_errors_are_unreadable() {
        use sonic_rs::{JsonContainerTrait, JsonValueTrait};
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(|req| {
                if req.path != "/products" {
                    return None;
                }
                let mut headers = http::HeaderMap::new();
                headers.insert(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/json"),
                );
                Some(ResponseLike::new(
                    axum::http::StatusCode::OK,
                    Some(
                        r#"{"data":{"_entities":[{"name":"x"}]},"errors":{"message":"nope"}}"#
                            .to_string(),
                    ),
                    Some(headers),
                ))
            })
            .build()
            .start()
            .await;
        let subgraphs_url = subgraphs.url();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: supergraph.graphql
                  error_masking:
                    all:
                      enabled: false
                  override_subgraph_urls:
                    subgraphs:
                      accounts:
                        url: "{subgraphs_url}/accounts"
                      reviews:
                        url: "{subgraphs_url}/reviews"
                      products:
                        url: "{subgraphs_url}/products"
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ me { reviews { id product { upc name } } } }", None, None)
            .await;

        assert!(res.status().is_success(), "Expected 200 OK");
        let body = res.json_body().await;
        let product = &body["data"]["me"]["reviews"][0]["product"];
        assert!(product["name"].is_null(), "{body}");
        let errors = body["errors"].as_array().expect("errors");
        assert_eq!(errors.len(), 1, "{body}");
        assert!(
            errors[0]["message"]
                .as_str()
                .unwrap()
                .starts_with("Failed to deserialize subgraph response"),
            "{body}"
        );
        assert_eq!(
            errors[0]["extensions"]["service"].as_str(),
            Some("products")
        );
    }

    // Subgraph returns 200, with a GraphQL body, with invalid content type
    #[ntex::test]
    async fn should_report_error_when_subgraph_responds_with_200_invalid_content_type() {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(|req| {
                if req.path != "/products" {
                    return None;
                }
                let mut headers = http::HeaderMap::new();
                headers.insert(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("text/html"),
                );
                Some(ResponseLike::new(
                    axum::http::StatusCode::OK,
                    Some(r#"{"errors": [{"message": "test"}]}"#.to_string()),
                    Some(headers),
                ))
            })
            .build()
            .start()
            .await;
        let subgraphs_url = subgraphs.url();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: supergraph.graphql
                  error_masking:
                    all:
                      enabled: false
                  override_subgraph_urls:
                    subgraphs:
                      accounts:
                        url: "{subgraphs_url}/accounts"
                      reviews:
                        url: "{subgraphs_url}/reviews"
                      products:
                        url: "{subgraphs_url}/products"
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ me { reviews { id product { upc name } } } }", None, None)
            .await;

        assert!(res.status().is_success(), "Expected 200 OK");

        // The subgraph's own error is propagated AND a `SUBREQUEST_HTTP_ERROR`
        // carrying the HTTP status is injected, while partial data is kept.
        insta::assert_snapshot!(
            res.json_body_string_pretty().await,
            @r#"
        {
          "data": {
            "me": {
              "reviews": [
                {
                  "id": "1",
                  "product": {
                    "upc": "1",
                    "name": null
                  }
                },
                {
                  "id": "2",
                  "product": {
                    "upc": "1",
                    "name": null
                  }
                }
              ]
            }
          },
          "errors": [
            {
              "message": "Invalid content type returned from subgraph 'products': 'text/html'",
              "extensions": {
                "code": "SUBREQUEST_MALFORMED_RESPONSE",
                "service": "products",
                "affectedPath": "me.reviews.@.product"
              }
            }
          ]
        }
        "#
        );
    }

    // Subgraph returns 200, with invalid JSON body
    #[ntex::test]
    async fn should_report_error_when_subgraph_responds_with_200_invalid_json_body() {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(|req| {
                if req.path != "/products" {
                    return None;
                }
                let mut headers = http::HeaderMap::new();
                headers.insert(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/json"),
                );
                Some(ResponseLike::new(
                    axum::http::StatusCode::OK,
                    Some(r#"bad json"#.to_string()),
                    Some(headers),
                ))
            })
            .build()
            .start()
            .await;
        let subgraphs_url = subgraphs.url();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: supergraph.graphql
                  error_masking:
                    all:
                      enabled: false
                  override_subgraph_urls:
                    subgraphs:
                      accounts:
                        url: "{subgraphs_url}/accounts"
                      reviews:
                        url: "{subgraphs_url}/reviews"
                      products:
                        url: "{subgraphs_url}/products"
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ me { reviews { id product { upc name } } } }", None, None)
            .await;

        assert!(res.status().is_success(), "Expected 200 OK");

        // The subgraph's own error is propagated AND a `SUBREQUEST_HTTP_ERROR`
        // carrying the HTTP status is injected, while partial data is kept.
        insta::assert_snapshot!(
            res.json_body_string_pretty().await,
            @r#"
        {
          "data": {
            "me": {
              "reviews": [
                {
                  "id": "1",
                  "product": {
                    "upc": "1",
                    "name": null
                  }
                },
                {
                  "id": "2",
                  "product": {
                    "upc": "1",
                    "name": null
                  }
                }
              ]
            }
          },
          "errors": [
            {
              "message": "Failed to deserialize subgraph response: Invalid JSON value at line 1 column 1\n\n\tbad json\n\t^.......\n",
              "extensions": {
                "code": "SUBREQUEST_MALFORMED_RESPONSE",
                "service": "products",
                "affectedPath": "me.reviews.@.product"
              }
            }
          ]
        }
        "#
        );
    }

    #[ntex::test]
    async fn should_return_full_message_for_a_client_caused_error() {
        let subgraphs = TestSubgraphs::builder().build().start().await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: supergraph.graphql
                "#
                .to_string(),
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ i bad query", None, None)
            .await;

        assert_eq!(
            res.status().as_u16(),
            400,
            "client-caused errors keep their real HTTP status"
        );

        insta::assert_snapshot!(
            res.json_body_string_pretty().await,
            @r#"
        {
          "errors": [
            {
              "message": "Failed to parse GraphQL operation: Parse error at 1:14: expected a selection, found the end of the document",
              "extensions": {
                "code": "GRAPHQL_PARSE_FAILED"
              }
            }
          ]
        }
        "#
        );
    }

    #[ntex::test]
    async fn should_return_generic_message_for_an_internal_error() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let mut coprocessor = TestCoprocessor::new().await;
        let host = coprocessor.host_with_port();

        let request_stage_mock = coprocessor
            .mock_stage("graphql.request")
            .with_status(500)
            .with_body("some sensitive internal coprocessor failure detail")
            .expect(1)
            .create();

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: supergraph.graphql
                  coprocessor:
                    url: http://{host}/coprocessor
                    protocol: http1
                    stages:
                      graphql:
                        request:
                          include:
                            body: [query]
                "#,
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ topProducts { name } }", None, None)
            .await;

        assert_eq!(res.status().as_u16(), 500, "internal errors return 500");

        insta::assert_snapshot!(
            res.json_body_string_pretty().await,
            @r#"
        {
          "errors": [
            {
              "message": "Internal server error",
              "extensions": {
                "code": "COPROCESSOR_UNEXPECTED_STATUS"
              }
            }
          ]
        }
        "#
        );

        request_stage_mock.assert_async().await;
    }

    /// `top` comes from `b`, fetched again at `make.query`. Its error's path is from `b`'s
    /// root: it goes under `make.query`, and it explains the null, so no other error comes
    /// with it.
    #[ntex::test]
    async fn error_of_a_query_fetched_at_a_path_goes_under_it() {
        let header = include_str!("../supergraph.graphql");
        let header = &header[..header.find("enum join__Graph").unwrap()];
        let sdl = format!(
            r#"{header}
enum join__Graph {{
  A @join__graph(name: "a", url: "http://0.0.0.0:4200/a")
  B @join__graph(name: "b", url: "http://0.0.0.0:4200/b")
}}
scalar link__Import
enum link__Purpose {{ SECURITY EXECUTION }}
type Query @join__type(graph: A) @join__type(graph: B) {{
  make: Payload @join__field(graph: A)
  top: String! @join__field(graph: B)
}}
type Payload @join__type(graph: A) {{ query: Query @join__field(graph: A) }}
type Mutation @join__type(graph: A) {{ noop: Boolean }}
type Subscription @join__type(graph: A) {{ noop: Boolean }}
"#
        );
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), sdl).unwrap();
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(|req| {
                let body = match req.path.as_str() {
                    "/a" => r#"{"data":{"make":{"query":{}}}}"#,
                    "/b" => r#"{"data":{"top":null},"errors":[{"message":"x","path":["top"]}]}"#,
                    _ => return None,
                };
                Some(ResponseLike::new(
                    http::StatusCode::OK,
                    Some(body.to_string()),
                    crate::some_header_map! { http::header::CONTENT_TYPE => "application/json" },
                ))
            })
            .build()
            .start()
            .await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(format!(
                "supergraph:\n  source: file\n  path: {}\nerror_masking:\n  all:\n    enabled: false\n",
                file.path().display()
            ))
            .build()
            .start()
            .await;
        let body = router
            .send_graphql_request("{ make { query { top } } }", None, None)
            .await
            .string_body()
            .await;
        assert_eq!(
            body,
            r#"{"data":{"make":{"query":null}},"errors":[{"message":"x","path":["make","query","top"],"extensions":{"code":"DOWNSTREAM_SERVICE_ERROR","service":"b","affectedPath":"make.query"}}]}"#
        );
    }

    #[ntex::test]
    /// An operation type the supergraph doesn't have passes validation (`__typename` is on
    /// every type), and is refused with a 400, not a worker panic
    async fn an_operation_type_the_supergraph_lacks_is_refused() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                "supergraph:\n  source: file\n  path: ../bin/router/fixture/tests/skip-entity-fetch.supergraph.graphql\n",
            )
            .build()
            .start()
            .await;
        let response = router
            .send_graphql_request("mutation { __typename }", None, None)
            .await;
        assert_eq!(response.status().as_u16(), 400);
        let body = response.string_body().await;
        assert!(body.contains("OPERATION_RESOLUTION_FAILURE"), "{body}");
    }

    /// A failed request carrying entity fetches at several paths names none of them
    #[ntex::test]
    async fn batched_entity_request_failure_has_no_affected_path() {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(|req| {
                if req.path != "/inventory" {
                    return None;
                }
                let mut headers = http::HeaderMap::new();
                headers.insert(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/json"),
                );
                Some(ResponseLike::new(
                    axum::http::StatusCode::OK,
                    Some("{}".to_string()),
                    Some(headers),
                ))
            })
            .build()
            .start()
            .await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph.graphql
                error_masking:
                    all:
                        enabled: false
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
        assert!(res.status().is_success());
        let body: serde_json::Value = serde_json::from_str(&res.string_body().await).unwrap();
        let inventory_errors: Vec<&serde_json::Value> = body["errors"]
            .as_array()
            .expect("errors")
            .iter()
            .filter(|e| e["extensions"]["service"] == "inventory")
            .collect();
        assert_eq!(
            subgraphs
                .get_requests_log("inventory")
                .map_or(0, |r| r.len()),
            1,
            "one batched inventory request expected"
        );
        assert!(!inventory_errors.is_empty());
        for e in inventory_errors {
            assert!(
                e["extensions"]["affectedPath"].is_null(),
                "a request with fetches at several paths has no affectedPath: {e}"
            );
        }
    }
}
