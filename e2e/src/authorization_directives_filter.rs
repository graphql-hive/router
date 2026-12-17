#[cfg(test)]
mod authorization_directives_in_filter_mode_e2e_tests {
    use jsonwebtoken::{encode, EncodingKey};
    use sonic_rs::{json, JsonValueMutTrait, Value};
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::testkit::{some_header_map, ClientResponseExt, TestRouter, TestSubgraphs};

    fn generate_jwt(payload: &Value) -> String {
        let pem = include_str!("../jwks.rsa512.pem");

        encode::<Value>(
            &jsonwebtoken::Header {
                alg: jsonwebtoken::Algorithm::RS512,
                kid: Some("test_id".to_string()),
                ..Default::default()
            },
            payload,
            &EncodingKey::from_rsa_pem(pem.as_bytes()).expect("failed to read pem"),
        )
        .expect("failed to create token")
    }

    fn authorization_header_with_scopes(scopes: &str) -> http::HeaderMap {
        authorization_header_with_claim("scope", scopes)
    }

    fn authorization_header_with_claim(claim_name: &str, value: &str) -> http::HeaderMap {
        let mut payload = json!({
            "sub": "user2",
            "iat": 1516239022,
            "exp": SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + 3600,
        });
        payload
            .as_object_mut()
            .expect("payload should be an object")
            .insert(claim_name, json!(value));

        some_header_map! {
            http::header::AUTHORIZATION => format!("Bearer {}", generate_jwt(&payload))
        }
        .unwrap()
    }

    /// Verifies that an unauthenticated request to a field protected by `@authenticated`
    /// results in an error and the field being nulled.
    #[ntex::test]
    async fn unauthenticated_access_to_authenticated_field() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                "{ me { id name } topProducts(first: 1) { upc } }",
                None,
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        let subgraph_requests = subgraphs.get_requests_log("accounts");
        assert_eq!(
            subgraph_requests.map(|r| r.len()).unwrap_or(0),
            0,
            "expected 0 requests to accounts subgraph"
        );

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "me": null,
            "topProducts": [
              {
                "upc": "1"
              }
            ]
          },
          "errors": [
            {
              "message": "Unauthorized field or type",
              "extensions": {
                "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                "affectedPath": "me"
              }
            }
          ]
        }
        "#);
    }

    /// A denied field the request skips isn't asked of the subgraph either: with only the
    /// skipped copy nothing is reported, with another copy that one gets the error
    #[ntex::test]
    async fn skipped_copy_of_a_denied_field_is_not_fetched() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;
        let send = |query: &'static str| {
            let router = &router;
            async move {
                router
                    .send_graphql_request(query, Some(json!({ "s": true })), None)
                    .await
            }
        };
        let reviews_asked_for_body = || {
            subgraphs
                .get_requests_log("reviews")
                .unwrap_or_default()
                .iter()
                .any(|r| {
                    let body = r.body.as_deref().unwrap_or_default();
                    String::from_utf8_lossy(body).contains("body")
                })
        };

        let res = send("query($s: Boolean!) { users { reviews { id body @skip(if: $s) } } }").await;
        assert!(res.status().is_success());
        let json = res.json_body_string_pretty().await;
        assert!(!json.contains("body") && !json.contains("errors"), "{json}");
        assert!(!reviews_asked_for_body());

        let res =
            send("query($s: Boolean!) { users { reviews { id body @skip(if: $s) body } } }").await;
        assert!(res.status().is_success());
        let json = res.json_body_string_pretty().await;
        assert!(json.contains("\"body\": null"), "{json}");
        assert_eq!(
            json.matches("UNAUTHORIZED_FIELD_OR_TYPE").count(),
            1,
            "{json}"
        );
        assert!(!reviews_asked_for_body());
    }

    #[ntex::test]
    async fn exposed_plan_leaves_out_denied_fields() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                supergraph:
                    source: file
                    path: supergraph-authz.graphql
                query_planner:
                    allow_expose: true
                jwt:
                    enabled: true
                    require_authentication: false
                    jwks_providers:
                        - source: file
                          path: jwks.rsa512.json
                "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                "{ me { id name } topProducts(first: 1) { upc } }",
                None,
                some_header_map! {
                    http::header::HeaderName::from_static(
                        hive_router::pipeline::execution::EXPOSE_QUERY_PLAN_HEADER.as_str()
                    ) => "true"
                },
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        let body = res.json_body_string_pretty().await;
        assert!(subgraphs
            .get_requests_log("accounts")
            .is_none_or(|r| r.is_empty()));
        assert!(body.contains("\"queryPlan\""), "{body}");
        assert!(body.contains("\"products\""), "{body}");
        assert!(!body.contains("\"accounts\""), "{body}");
    }

    /// Verifies that an unauthenticated request to a field protected by `@authenticated`
    /// results in an error and the field being nulled.
    /// This test makes sure that filtered queries with empty selection sets are handled correctly.
    #[ntex::test]
    async fn unauthenticated_access_to_authenticated_field_empty_query() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ me { id } }", None, None)
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        let subgraph_requests = subgraphs.get_requests_log("accounts");
        assert_eq!(
            subgraph_requests.map(|r| r.len()).unwrap_or(0),
            0,
            "expected 0 requests to accounts subgraph"
        );

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "me": null
          },
          "errors": [
            {
              "message": "Unauthorized field or type",
              "extensions": {
                "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                "affectedPath": "me"
              }
            }
          ]
        }
        "#);
    }

    /// Verifies that an authenticated request (with a valid JWT) to a field protected
    /// by `@authenticated` is successful.
    #[ntex::test]
    async fn authenticated_access_to_authenticated_field() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                "{ me { id name } }",
                None,
                Some(authorization_header_with_scopes("")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        let subgraph_requests = subgraphs.get_requests_log("accounts").unwrap_or_default();
        assert_eq!(
            subgraph_requests.len(),
            1,
            "expected 1 request to accounts subgraph"
        );

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "me": {
              "id": "1",
              "name": "Uri Goldshtein"
            }
          }
        }
        "#);
    }

    /// Verifies that an authenticated request with the correct scope can access a field
    /// protected by `@requiresScopes`.
    #[ntex::test]
    async fn authenticated_access_to_scoped_field() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                "{ me { birthday } }",
                None,
                Some(authorization_header_with_scopes("read:birthday")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        let subgraph_requests = subgraphs.get_requests_log("accounts").unwrap_or_default();
        assert_eq!(
            subgraph_requests.len(),
            1,
            "expected 1 request to accounts subgraph"
        );

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "me": {
              "birthday": 1234567890
            }
          }
        }
        "#);
    }

    /// Verifies that when `jwt.scopes_claim` is configured to a custom claim name (e.g. `roles`,
    /// as used for Microsoft Entra ID app roles), `@requiresScopes` is evaluated against that
    /// claim instead of the default `scope`/`scopes` claim.
    #[ntex::test]
    async fn authenticated_access_to_scoped_field_with_custom_scopes_claim() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth_custom_scopes_claim.router.yaml")
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                "{ me { birthday } }",
                None,
                Some(authorization_header_with_claim("roles", "read:birthday")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        let subgraph_requests = subgraphs.get_requests_log("accounts").unwrap_or_default();
        assert_eq!(
            subgraph_requests.len(),
            1,
            "expected 1 request to accounts subgraph"
        );

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "me": {
              "birthday": 1234567890
            }
          }
        }
        "#);
    }

    /// Verifies that when `jwt.scopes_claim` is configured to a custom claim name, the default
    /// `scope` claim is no longer consulted, so a token granting the required scope only via
    /// `scope` (and not the configured claim) is treated as unauthorized.
    #[ntex::test]
    async fn default_scope_claim_is_ignored_when_custom_scopes_claim_is_configured() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth_custom_scopes_claim.router.yaml")
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                "{ me { birthday } }",
                None,
                Some(authorization_header_with_claim("scope", "read:birthday")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "me": {
              "birthday": null
            }
          },
          "errors": [
            {
              "message": "Unauthorized field or type",
              "extensions": {
                "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                "affectedPath": "me.birthday"
              }
            }
          ]
        }
        "#);
    }

    /// Tests a complex query with multiple fields (some protected, some not) when the
    /// user is unauthenticated. Fields protected by `@authenticated` should be nulled.
    #[ntex::test]
    async fn complex_query_unauthenticated() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"
            query GetProductsAndMe {
                topProducts(first: 2) {
                    upc
                    name
                    price
                }
                me {
                    id
                    name
                    birthday
                }
            }
            "#,
                None,
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "topProducts": null,
            "me": null
          },
          "errors": [
            {
              "message": "Unauthorized field or type",
              "extensions": {
                "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                "affectedPath": "topProducts.price"
              }
            },
            {
              "message": "Unauthorized field or type",
              "extensions": {
                "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                "affectedPath": "me"
              }
            }
          ]
        }
        "#);
    }

    /// Tests a complex query with an authenticated user but missing some required scopes.
    /// Fields with unmet scope requirements should be nulled.
    #[ntex::test]
    async fn complex_query_partially_authorized() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"
            query GetProductsAndMe {
                topProducts(first: 2) {
                    upc
                    name
                    price
                    notes
                }
                me {
                    id
                    name
                    birthday
                }
            }
            "#,
                None,
                Some(authorization_header_with_scopes("read:price")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "topProducts": [
              {
                "upc": "1",
                "name": "Table",
                "price": 899,
                "notes": null
              },
              {
                "upc": "2",
                "name": "Couch",
                "price": 1299,
                "notes": null
              }
            ],
            "me": {
              "id": "1",
              "name": "Uri Goldshtein",
              "birthday": null
            }
          },
          "errors": [
            {
              "message": "Unauthorized field or type",
              "extensions": {
                "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                "affectedPath": "topProducts.notes"
              }
            },
            {
              "message": "Unauthorized field or type",
              "extensions": {
                "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                "affectedPath": "me.birthday"
              }
            }
          ]
        }
        "#);
    }

    /// Tests a complex query with all required scopes, ensuring everything is accessible.
    #[ntex::test]
    async fn complex_query_fully_authorized() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"
            query GetProductsAndMe {
                topProducts(first: 2) {
                    upc
                    name
                    price
                    notes
                }
                me {
                    id
                    name
                    birthday
                }
            }
            "#,
                None,
                Some(authorization_header_with_scopes(
                    "read:price read:notes read:birthday",
                )),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "topProducts": [
              {
                "upc": "1",
                "name": "Table",
                "price": 899,
                "notes": "Notes for table"
              },
              {
                "upc": "2",
                "name": "Couch",
                "price": 1299,
                "notes": "Notes for couch"
              }
            ],
            "me": {
              "id": "1",
              "name": "Uri Goldshtein",
              "birthday": 1234567890
            }
          }
        }
        "#);
    }

    /// Tests @requiresScopes with AND logic (scopes in same inner array)
    /// The `internal` field requires BOTH "read:internal" AND "admin"
    #[ntex::test]
    async fn scope_and_condition_failure() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        // Has only "read:internal" but not "admin" - should fail
        let res = router
            .send_graphql_request(
                r#"
            query {
                topProducts(first: 1) {
                    upc
                    internal
                }
            }
            "#,
                None,
                Some(authorization_header_with_scopes("read:internal")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "topProducts": [
              {
                "upc": "1",
                "internal": null
              }
            ]
          },
          "errors": [
            {
              "message": "Unauthorized field or type",
              "extensions": {
                "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                "affectedPath": "topProducts.internal"
              }
            }
          ]
        }
        "#);

        // Has only "admin" but not "read:internal" - should fail
        let res = router
            .send_graphql_request(
                r#"
            query {
                topProducts(first: 1) {
                    upc
                    internal
                }
            }
            "#,
                None,
                Some(authorization_header_with_scopes("admin")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "topProducts": [
              {
                "upc": "1",
                "internal": null
              }
            ]
          },
          "errors": [
            {
              "message": "Unauthorized field or type",
              "extensions": {
                "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                "affectedPath": "topProducts.internal"
              }
            }
          ]
        }
        "#);

        // Has both "read:internal" AND "admin" - should succeed
        let res = router
            .send_graphql_request(
                r#"
            query {
                topProducts(first: 1) {
                    upc
                    internal
                }
            }
            "#,
                None,
                Some(authorization_header_with_scopes("read:internal admin")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "topProducts": [
              {
                "upc": "1",
                "internal": "Internal for table"
              }
            ]
          }
        }
        "#);
    }

    /// Tests @include directive with authorized field
    #[ntex::test]
    async fn include_authorized_field_with_true() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                "query($include: Boolean!) { me { id name @include(if: $include) } }",
                Some(json!({"include": true})),
                Some(authorization_header_with_scopes("")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "me": {
              "id": "1",
              "name": "Uri Goldshtein"
            }
          }
        }
        "#);
    }

    /// Tests @include directive with authorized field set to false
    #[ntex::test]
    async fn include_authorized_field_with_false() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                "query($include: Boolean!) { me { id name @include(if: $include) } }",
                Some(json!({"include": false})),
                Some(authorization_header_with_scopes("")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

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

    /// Tests @include directive with unauthorized field set to false - should not error
    #[ntex::test]
    async fn include_unauthorized_field_with_false() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                "query($include: Boolean!) { me { id birthday @include(if: $include) } }",
                Some(json!({"include": false})),
                Some(authorization_header_with_scopes("")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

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

    /// Tests @skip directive with authorized field set to true
    #[ntex::test]
    async fn skip_authorized_field_with_true() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                "query($skip: Boolean!) { me { id name @skip(if: $skip) } }",
                Some(json!({"skip": true})),
                Some(authorization_header_with_scopes("")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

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

    /// Tests @skip directive with authorized field set to false
    #[ntex::test]
    async fn skip_authorized_field_with_false() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                "query($skip: Boolean!) { me { id name @skip(if: $skip) } }",
                Some(json!({"skip": false})),
                Some(authorization_header_with_scopes("")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "me": {
              "id": "1",
              "name": "Uri Goldshtein"
            }
          }
        }
        "#);
    }

    /// Tests @include directive with unauthorized field set to true - should error
    #[ntex::test]
    async fn include_unauthorized_field_with_true() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                "query($include: Boolean!) { me { id birthday @include(if: $include) } }",
                Some(json!({"include": true})),
                Some(authorization_header_with_scopes("")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "me": {
              "id": "1",
              "birthday": null
            }
          },
          "errors": [
            {
              "message": "Unauthorized field or type",
              "extensions": {
                "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                "affectedPath": "me.birthday"
              }
            }
          ]
        }
        "#);
    }

    /// Tests @requiresScopes with AND logic (scopes in same inner array)
    #[ntex::test]
    async fn test_scope_and_logic() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        // internal field requires: [["read:internal", "admin"]]
        // Must have BOTH scopes
        let res = router
            .send_graphql_request(
                r#"
            query {
                topProducts(first: 1) {
                    upc
                    internal
                }
            }
            "#,
                None,
                Some(authorization_header_with_scopes("read:internal admin")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "topProducts": [
              {
                "upc": "1",
                "internal": "Internal for table"
              }
            ]
          }
        }
        "#);

        // With only one scope - should fail
        let res = router
            .send_graphql_request(
                r#"
            query {
                topProducts(first: 1) {
                    upc
                    internal
                }
            }
            "#,
                None,
                Some(authorization_header_with_scopes("read:internal")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "topProducts": [
              {
                "upc": "1",
                "internal": null
              }
            ]
          },
          "errors": [
            {
              "message": "Unauthorized field or type",
              "extensions": {
                "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                "affectedPath": "topProducts.internal"
              }
            }
          ]
        }
        "#);
    }

    /// Tests @requiresScopes with OR logic (scopes in different inner arrays)
    #[ntex::test]
    async fn test_scope_or_logic() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        // notes field requires: [["read:notes"], ["admin"]]
        // Need EITHER "read:notes" OR "admin"

        // With "read:notes" - should succeed
        let res = router
            .send_graphql_request(
                r#"
            query {
                topProducts(first: 1) {
                    upc
                    notes
                }
            }
            "#,
                None,
                Some(authorization_header_with_scopes("read:notes")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "topProducts": [
              {
                "upc": "1",
                "notes": "Notes for table"
              }
            ]
          }
        }
        "#);

        // With "admin" - should also succeed
        let res = router
            .send_graphql_request(
                r#"
            query {
                topProducts(first: 1) {
                    upc
                    notes
                }
            }
            "#,
                None,
                Some(authorization_header_with_scopes("admin")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "topProducts": [
              {
                "upc": "1",
                "notes": "Notes for table"
              }
            ]
          }
        }
        "#);

        // Without either scope - should fail
        let res = router
            .send_graphql_request(
                r#"
            query {
                topProducts(first: 1) {
                    upc
                    notes
                }
            }
            "#,
                None,
                Some(authorization_header_with_scopes("")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "topProducts": [
              {
                "upc": "1",
                "notes": null
              }
            ]
          },
          "errors": [
            {
              "message": "Unauthorized field or type",
              "extensions": {
                "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                "affectedPath": "topProducts.notes"
              }
            }
          ]
        }
        "#);
    }

    /// `body` is nullable: its null stays on it, the reviews and products around it stay
    #[ntex::test]
    async fn unauthorized_nullable_field_nulls_only_itself() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"{ topProducts(first: 1) { reviews { body } } }"#,
                None,
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "topProducts": [
              {
                "reviews": [
                  {
                    "body": null
                  },
                  {
                    "body": null
                  },
                  {
                    "body": null
                  },
                  {
                    "body": null
                  }
                ]
              }
            ]
          },
          "errors": [
            {
              "message": "Unauthorized field or type",
              "extensions": {
                "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                "affectedPath": "topProducts.reviews.body"
              }
            }
          ]
        }
        "#);
    }

    /// A denied non-null field nulls its parent, and the parent's other fields aren't fetched
    /// either: `price` is `Int!`, so every product is null and there's nothing to ask for
    #[ntex::test]
    async fn nulled_parent_of_denied_field_is_not_fetched() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"{ topProducts(first: 1) { upc name price } }"#,
                None,
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        let body = res.json_body_string_pretty().await;

        assert_eq!(
            subgraphs
                .get_requests_log("products")
                .map(|r| r.len())
                .unwrap_or(0),
            0,
            "expected no requests to products"
        );
        insta::assert_snapshot!(body, @r#"
        {
          "data": {
            "topProducts": null
          },
          "errors": [
            {
              "message": "Unauthorized field or type",
              "extensions": {
                "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                "affectedPath": "topProducts.price"
              }
            }
          ]
        }
        "#);
    }

    /// Test querying interface field directly requires authentication
    /// According to spec: interface field policy is AND of all implementing types
    /// SocialAccount.url requires @authenticated on both TwitterAccount and GitHubAccount
    #[ntex::test]
    async fn interface_field_authenticated_on_interface() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        // Unauthenticated - should reject entire query
        let res = router
            .send_graphql_request("{ me { socialAccounts { url } } }", None, None)
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
          {
            "data": {
              "me": null
            },
            "errors": [
              {
                "message": "Unauthorized field or type",
                "extensions": {
                  "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                  "affectedPath": "me"
                }
              }
            ]
          }
        "#);

        // Authenticated - should succeed
        let res = router
            .send_graphql_request(
                "{ me { socialAccounts { url } } }",
                None,
                Some(authorization_header_with_scopes("")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
          {
            "data": {
              "me": {
                "socialAccounts": [
                  {
                    "url": "https://twitter.com/urigo"
                  },
                  {
                    "url": "https://github.com/urigo"
                  }
                ]
              }
            }
          }
        "#);
    }

    /// Test querying interface field directly with @requiresScopes
    /// According to spec: interface field policy is AND of all implementing types
    /// SocialAccount.handle effective policy:
    ///   TwitterAccount.handle requires [["read:twitter_handle"]]
    ///   GitHubAccount.handle requires [["read:github_handle"]]
    ///   Combined (AND): [["read:twitter_handle", "read:github_handle"]]
    /// Query: socialAccounts { handle }
    /// Expected: Requires BOTH read:twitter_handle AND read:github_handle
    #[ntex::test]
    async fn interface_field_requires_all_implementor_scopes() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        // No scopes - should reject
        let res = router
            .send_graphql_request(
                "{ me { socialAccounts { handle } } }",
                None,
                Some(authorization_header_with_scopes("")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
          {
            "data": {
              "me": null
            },
            "errors": [
              {
                "message": "Unauthorized field or type",
                "extensions": {
                  "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                  "affectedPath": "me.socialAccounts.handle"
                }
              }
            ]
          }
        "#);

        // Only twitter scope - should reject
        let res = router
            .send_graphql_request(
                "{ me { socialAccounts { handle } } }",
                None,
                Some(authorization_header_with_scopes("read:twitter_handle")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
          {
            "data": {
              "me": null
            },
            "errors": [
              {
                "message": "Unauthorized field or type",
                "extensions": {
                  "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                  "affectedPath": "me.socialAccounts.handle"
                }
              }
            ]
          }
        "#);

        // Both scopes - should succeed
        let res = router
            .send_graphql_request(
                "{ me { socialAccounts { handle } } }",
                None,
                Some(authorization_header_with_scopes(
                    "read:twitter_handle read:github_handle",
                )),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
          {
            "data": {
              "me": {
                "socialAccounts": [
                  {
                    "handle": "@urigo"
                  },
                  {
                    "handle": "urigo"
                  }
                ]
              }
            }
          }
        "#);
    }

    /// Test querying multiple interface fields with different requirements
    /// Query: socialAccounts { url handle }
    /// Expected: Requires authentication AND both handle scopes
    #[ntex::test]
    async fn interface_field_authenticated_and_scoped() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        // Unauthenticated - should reject
        let res = router
            .send_graphql_request("{ me { socialAccounts { url handle } } }", None, None)
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "me": null
          },
          "errors": [
            {
              "message": "Unauthorized field or type",
              "extensions": {
                "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                "affectedPath": "me"
              }
            }
          ]
        }
        "#);

        // Authenticated but no scopes - should reject on handle
        let res = router
            .send_graphql_request(
                "{ me { socialAccounts { url handle } } }",
                None,
                Some(authorization_header_with_scopes("")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
          {
            "data": {
              "me": null
            },
            "errors": [
              {
                "message": "Unauthorized field or type",
                "extensions": {
                  "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                  "affectedPath": "me.socialAccounts.handle"
                }
              }
            ]
          }
        "#);

        // Authenticated with both scopes - should succeed
        let res = router
            .send_graphql_request(
                "{ me { socialAccounts { url handle } } }",
                None,
                Some(authorization_header_with_scopes(
                    "read:twitter_handle read:github_handle",
                )),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
          {
            "data": {
              "me": {
                "socialAccounts": [
                  {
                    "url": "https://twitter.com/urigo",
                    "handle": "@urigo"
                  },
                  {
                    "url": "https://github.com/urigo",
                    "handle": "urigo"
                  }
                ]
              }
            }
          }
        "#);
    }

    /// Test inline fragment on specific implementor
    /// According to spec section 4.3.2: When using inline fragments, authorization is
    /// applied based on the concrete type within the fragment
    /// Query: socialAccounts { ... on GitHubAccount { handle } }
    /// Expected: Only requires read:github_handle scope
    #[ntex::test]
    async fn interface_inline_fragment_github_only() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        // Only github scope - should succeed
        let res = router
            .send_graphql_request(
                "{ me { socialAccounts { ... on GitHubAccount { handle } } } }",
                None,
                Some(authorization_header_with_scopes("read:github_handle")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "me": {
              "socialAccounts": [
                {},
                {
                  "handle": "urigo"
                }
              ]
            }
          }
        }
        "#);

        // No scope - should reject the entire query
        let res = router
            .send_graphql_request(
                "{ me { socialAccounts { ... on GitHubAccount { handle } } } }",
                None,
                Some(authorization_header_with_scopes("")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
          {
            "data": {
              "me": null
            },
            "errors": [
              {
                "message": "Unauthorized field or type",
                "extensions": {
                  "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                  "affectedPath": "me.socialAccounts.handle"
                }
              }
            ]
          }
        "#);
    }

    /// Test inline fragment on TwitterAccount
    /// Query: socialAccounts { ... on TwitterAccount { handle } }
    /// Expected: Only requires read:twitter_handle scope
    #[ntex::test]
    async fn interface_inline_fragment_twitter_only() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        // Only twitter scope - should succeed
        let res = router
            .send_graphql_request(
                "{ me { socialAccounts { ... on TwitterAccount { handle } } } }",
                None,
                Some(authorization_header_with_scopes("read:twitter_handle")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
          {
            "data": {
              "me": {
                "socialAccounts": [
                  {
                    "handle": "@urigo"
                  },
                  {}
                ]
              }
            }
          }
        "#);

        // No scope - should reject the entire query
        let res = router
            .send_graphql_request(
                "{ me { socialAccounts { ... on TwitterAccount { handle } } } }",
                None,
                Some(authorization_header_with_scopes("")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
          {
            "data": {
              "me": null
            },
            "errors": [
              {
                "message": "Unauthorized field or type",
                "extensions": {
                  "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                  "affectedPath": "me.socialAccounts.handle"
                }
              }
            ]
          }
        "#);
    }

    /// Test inline fragments on BOTH implementors
    /// Query: socialAccounts { ... on GitHubAccount { handle } ... on TwitterAccount { handle } }
    /// According to spec: When querying with multiple fragments, all must be authorized
    /// Expected: Requires BOTH scopes (should reject if only partial access)
    #[ntex::test]
    async fn interface_inline_fragments_both_implementors() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        // Only twitter scope - should reject (not partially succeed)
        let res = router
            .send_graphql_request(
                "{ me { socialAccounts { ... on GitHubAccount { handle } ... on TwitterAccount { handle } } } }",
                None,
                Some(authorization_header_with_scopes("read:twitter_handle")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
          {
            "data": {
              "me": null
            },
            "errors": [
              {
                "message": "Unauthorized field or type",
                "extensions": {
                  "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                  "affectedPath": "me.socialAccounts.handle"
                }
              }
            ]
          }
        "#);

        // Only github scope - should also reject
        let res = router
            .send_graphql_request(
                "{ me { socialAccounts { ... on GitHubAccount { handle } ... on TwitterAccount { handle } } } }",
                None,
                Some(authorization_header_with_scopes("read:github_handle")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
          {
            "data": {
              "me": null
            },
            "errors": [
              {
                "message": "Unauthorized field or type",
                "extensions": {
                  "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                  "affectedPath": "me.socialAccounts.handle"
                }
              }
            ]
          }
        "#);

        // Both scopes - should succeed
        let res = router
            .send_graphql_request(
                "{ me { socialAccounts { ... on GitHubAccount { handle } ... on TwitterAccount { handle } } } }",
                None,
                Some(authorization_header_with_scopes(
                    "read:twitter_handle read:github_handle",
                )),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
          {
            "data": {
              "me": {
                "socialAccounts": [
                  {
                    "handle": "@urigo"
                  },
                  {
                    "handle": "urigo"
                  }
                ]
              }
            }
          }
        "#);
    }

    /// Test inline fragment with authenticated field
    /// Query: socialAccounts { ... on GitHubAccount { url handle } }
    /// Expected: Requires authentication and read:github_handle
    #[ntex::test]
    async fn interface_inline_fragment_authenticated_and_scoped() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        // Authenticated with github scope - should succeed
        let res = router
            .send_graphql_request(
                "{ me { socialAccounts { ... on GitHubAccount { url handle } } } }",
                None,
                Some(authorization_header_with_scopes("read:github_handle")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
          {
            "data": {
              "me": {
                "socialAccounts": [
                  {},
                  {
                    "url": "https://github.com/urigo",
                    "handle": "urigo"
                  }
                ]
              }
            }
          }
        "#);
    }

    /// Test inline fragment with unprotected field
    /// Query: socialAccounts { ... on TwitterAccount { followers } }
    /// Expected: No auth required (followers is not protected)
    #[ntex::test]
    async fn interface_inline_fragment_unprotected_field() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        // Authenticated but no scopes - should succeed (followers is unprotected)
        let res = router
            .send_graphql_request(
                "{ me { socialAccounts { ... on TwitterAccount { followers } } } }",
                None,
                Some(authorization_header_with_scopes("")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
          {
            "data": {
              "me": {
                "socialAccounts": [
                  {
                    "followers": 1000
                  },
                  {}
                ]
              }
            }
          }
        "#);
    }

    /// Test inline fragments with mixed authenticated fields (no scopes)
    /// Query: socialAccounts { ... on GitHubAccount { url repoCount } ... on TwitterAccount { url followers } }
    /// Expected: Requires authentication only (no scopes needed)
    #[ntex::test]
    async fn interface_inline_fragments_authenticated_no_scopes() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        // Authenticated without scopes - should succeed
        let res = router
            .send_graphql_request(
                "{ me { socialAccounts { ... on GitHubAccount { url repoCount } ... on TwitterAccount { url followers } } } }",
                None,
                Some(authorization_header_with_scopes("")),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
          {
            "data": {
              "me": {
                "socialAccounts": [
                  {
                    "url": "https://twitter.com/urigo",
                    "followers": 1000
                  },
                  {
                    "url": "https://github.com/urigo",
                    "repoCount": 42
                  }
                ]
              }
            }
          }
        "#);
    }

    /// Test __typename and handle field authorization on interface
    /// Query: socialAccounts { __typename handle }
    /// Expected: handle field filtered without scopes, __typename shown with proper auth
    #[ntex::test]
    async fn interface_field_authorization_with_typename() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;

        // Authenticated with no scopes - should reject on handle field
        let res = router
            .send_graphql_request(
                "{ me { socialAccounts { __typename handle } } }",
                None,
                Some(authorization_header_with_scopes("")),
            )
            .await;

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
          {
            "data": {
              "me": null
            },
            "errors": [
              {
                "message": "Unauthorized field or type",
                "extensions": {
                  "code": "UNAUTHORIZED_FIELD_OR_TYPE",
                  "affectedPath": "me.socialAccounts.handle"
                }
              }
            ]
          }
        "#);

        assert!(res.status().is_success(), "Expected 200 OK");

        // With both scopes - should get both fields
        let res = router
            .send_graphql_request(
                "{ me { socialAccounts { __typename handle } } }",
                None,
                Some(authorization_header_with_scopes(
                    "read:twitter_handle read:github_handle",
                )),
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
          {
            "data": {
              "me": {
                "socialAccounts": [
                  {
                    "__typename": "TwitterAccount",
                    "handle": "@urigo"
                  },
                  {
                    "__typename": "GitHubAccount",
                    "handle": "urigo"
                  }
                ]
              }
            }
          }
        "#);
    }

    /// The plan is keyed on what this query lost: users who lose the same fields here share one
    /// plan, whatever else they're denied; a user who loses other fields here gets another
    #[ntex::test]
    async fn users_who_lose_the_same_fields_share_a_plan() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;
        let runtime = router
            .schema_state()
            .configured_runtime()
            .expect("configured runtime to exist");
        let query = "{ topProducts(first: 1) { upc price notes } }";
        // both lose `price` and `notes`; one may see `shippingEstimate`, the other `birthday`,
        // and the query asks for neither
        for (scopes, plans) in [
            ("read:shipping", 1),
            ("read:birthday", 1),
            // loses only `notes`
            ("read:price", 2),
        ] {
            let res = router
                .send_graphql_request(query, None, Some(authorization_header_with_scopes(scopes)))
                .await;
            assert!(res.status().is_success(), "Expected 200 OK");
            runtime.plan_cache.run_pending_tasks().await;
            assert_eq!(runtime.plan_cache.entry_count(), plans, "{scopes}");
        }
    }

    fn abstract_router_config() -> String {
        format!(
            r#"
            supergraph:
                source: file
                path: "{e2e}/supergraph-authz-abstract.graphql"
            jwt:
                enabled: true
                require_authentication: false
                jwks_providers:
                    - source: file
                      path: "{e2e}/jwks.rsa512.json"
            "#,
            e2e = env!("CARGO_MANIFEST_DIR"),
        )
    }

    /// `...H` on the interface inside `... on TwitterAccount`: `handle` has TwitterAccount's
    /// rule, not the stricter interface one, also when another field is denied
    #[ntex::test]
    async fn interface_spread_inside_an_object_fragment_has_the_object_rules() {
        use sonic_rs::{JsonContainerTrait, JsonValueTrait};
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .file_config("configs/jwt_auth.directives.router.yaml")
            .build()
            .start()
            .await;
        let res = router
            .send_graphql_request(
                "{ me { id birthday socialAccounts { ... on TwitterAccount { ...H } } } } \
                 fragment H on SocialAccount { handle }",
                None,
                Some(authorization_header_with_scopes("read:twitter_handle")),
            )
            .await;
        let body = res.json_body().await;
        assert_eq!(
            body["data"]["me"]["socialAccounts"][0]["handle"].as_str(),
            Some("@urigo"),
            "{body}"
        );
        let errors = body["errors"].as_array().expect("errors");
        assert_eq!(errors.len(), 1, "{body}");
        assert_eq!(
            errors[0]["extensions"]["affectedPath"].as_str(),
            Some("me.birthday")
        );
    }

    /// `... on Account` inside a union: each member's own rule decides
    #[ntex::test]
    async fn interface_fragment_in_a_union_is_fetched_for_the_members_that_allow_it() {
        use crate::testkit::mock_subgraphs::mock_subgraphs;
        use sonic_rs::{JsonContainerTrait, JsonValueTrait};
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mock_subgraphs(serde_json::json!({
                "main": { "query": { "feed": [
                    { "__typename": "Tw", "handle": "@tw" },
                    { "__typename": "Gh", "handle": "gh" }
                ] } }
            })))
            .build()
            .start()
            .await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(abstract_router_config())
            .build()
            .start()
            .await;
        let res = router
            .send_graphql_request(
                "{ feed { __typename ... on Account { handle } } }",
                None,
                Some(authorization_header_with_scopes("tw")),
            )
            .await;
        let body = res.json_body().await;
        assert_eq!(
            body["data"]["feed"][0]["handle"].as_str(),
            Some("@tw"),
            "{body}"
        );
        assert!(body["data"]["feed"][1]["handle"].is_null(), "{body}");
        assert_eq!(
            body["errors"].as_array().map(|e| e.len()),
            Some(1),
            "{body}"
        );
    }

    /// `... on Node` inside a `Viewer`: the interface's own type rule doesn't apply
    #[ntex::test]
    async fn interface_type_rule_skips_a_fragment_inside_an_object() {
        use crate::testkit::mock_subgraphs::mock_subgraphs;
        use sonic_rs::JsonValueTrait;
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mock_subgraphs(serde_json::json!({
                "main": { "query": {
                    "viewer": { "__typename": "Viewer", "id": "v1", "name": "Ann" }
                } }
            })))
            .build()
            .start()
            .await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(abstract_router_config())
            .build()
            .start()
            .await;
        let res = router
            .send_graphql_request("{ viewer { name ... on Node { id } } }", None, None)
            .await;
        let body = res.json_body().await;
        assert_eq!(body["data"]["viewer"]["id"].as_str(), Some("v1"), "{body}");
        assert!(body.get("errors").is_none(), "{body}");
    }
}
