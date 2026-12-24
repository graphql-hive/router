#[cfg(test)]
mod issues_e2e_tests {
    use serde_json::json;

    use crate::testkit::{
        mock_subgraphs::mock_subgraphs, ClientResponseExt, Started, TestRouter, TestSubgraphs,
    };

    #[ntex::test]
    /// https://github.com/graphql-hive/federation-gateway-audit `src/test-suites/null-keys`
    async fn federation_audit_null_keys() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.null-keys.graphql
                  override_subgraph_urls:
                    subgraphs:
                      a:
                        url: "http://{host}/a"
                      b:
                        url: "http://{host}/b"
                      c:
                        url: "http://{host}/c"
                  "#
            ))
            .build()
            .start()
            .await;

        let _a = server
            .mock("POST", "/a")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"data":{"bookContainers":[
                    {"book":{"__typename":"Book","upc":"b1"}},
                    {"book":{"__typename":"Book","upc":"b2"}},
                    {"book":{"__typename":"Book","upc":"b3"}}
                ]}}"#,
            )
            .create();

        let _b = server
            .mock("POST", "/b")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"data":{"_entities":[
                    {"__typename":"Book","id":"1"},
                    {"__typename":"Book","id":"2"},
                    null
                ]}}"#,
            )
            .create();

        let _c_invalid = server
            .mock("POST", "/c")
            .match_request(|r| {
                let body = String::from_utf8(r.body().unwrap().clone()).unwrap();
                body.contains(r#"{"__typename":"Book"}"#)
            })
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"data":{"_entities":[
                    {"__typename":"Book","author":{"__typename":"Author","name":"Alice"}},
                    {"__typename":"Book","author":{"__typename":"Author","name":"Bob"}},
                    null
                ]},"errors":[{"message":"Invalid reference","path":["_entities",2]}]}"#,
            )
            .create();
        let _c_ok = server
            .mock("POST", "/c")
            .match_request(|r| {
                let body = String::from_utf8(r.body().unwrap().clone()).unwrap();
                !body.contains(r#"{"__typename":"Book"}"#)
            })
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"data":{"_entities":[
                    {"__typename":"Book","author":{"__typename":"Author","name":"Alice"}},
                    {"__typename":"Book","author":{"__typename":"Author","name":"Bob"}}
                ]}}"#,
            )
            .create();

        let res = router
            .send_graphql_request(
                r#"query { bookContainers { book { upc author { name } } } }"#,
                None,
                None,
            )
            .await;

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "bookContainers": [
              {
                "book": {
                  "upc": "b1",
                  "author": {
                    "name": "Alice"
                  }
                }
              },
              {
                "book": {
                  "upc": "b2",
                  "author": {
                    "name": "Bob"
                  }
                }
              },
              {
                "book": {
                  "upc": "b3",
                  "author": null
                }
              }
            ]
          }
        }
        "#);
    }

    #[ntex::test]
    /// https://github.com/graphql-hive/router/issues/880
    async fn issue_880_null_in_required_field() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.880.graphql
                  query_planner:
                    allow_expose: true
                  override_subgraph_urls:
                    subgraphs:
                      accounts:
                        url: "http://{host}/accounts"
                      products:
                        url: "http://{host}/products"
                  "#
            ))
            .build()
            .start()
            .await;

        // QueryPlan {
        //   Sequence {
        //     Fetch(service: "products") {
        //       {
        //         ad(id: "1") {
        //           id
        //           branch {
        //             __typename
        //             id
        //           }
        //         }
        //       }
        //     },
        let products_query_mock = server
            .mock("POST", "/products")
            .match_request(|r| {
                let body = r.body().unwrap();
                let body_str = String::from_utf8(body.clone()).unwrap();

                body_str.contains("ad(")
            })
            .expect(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"
                {
                  "data": {
                    "ad": { "id": "1", "branch": { "__typename": "Branch", "id": "branch-1" } }
                  }
                }
                "#,
            )
            .create();

        // Flatten(path: "ad.branch") {
        //   Fetch(service: "accounts") {
        //     {
        //       ... on Branch {
        //         __typename
        //         id
        //       }
        //     } =>
        //     {
        //       ... on Branch {
        //         contactOptions {
        //           email
        //           user {
        //             name
        //             id
        //           }
        //         }
        //       }
        //     }
        //   },
        // },
        let accounts_mock = server
            .mock("POST", "/accounts")
            .expect(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "data": {
                  "_entities": [
                    { "__typename": "Branch", "id": "branch-1", "contactOptions": null }
                  ]
                }
              }
              "#,
            )
            .create();

        //     Flatten(path: "ad") {
        //       Fetch(service: "products") {
        //         {
        //           ... on Ad {
        //             __typename
        //             branch {
        //               contactOptions {
        //                 email
        //                 user {
        //                   id
        //                   name
        //                 }
        //               }
        //             }
        //             id
        //           }
        //         } =>
        //         {
        //           ... on Ad {
        //             contactOptions {
        //               email
        //             }
        //           }
        //         }
        //       },
        //     },
        //   },
        // },
        let _products_entities_mock_valid_json = server
            .mock("POST", "/products")
            .match_request(|r| {
                let body = r.body().unwrap();
                let body_str = String::from_utf8(body.clone()).unwrap();
                if !body_str.contains("$representations") {
                    return false;
                }

                sonic_rs::from_slice::<sonic_rs::Value>(body).is_ok()
            })
            .expect(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "data": {
                  "_entities": [
                    { "__typename": "Ad", "contactOptions": null }
                  ]
                }
              }
              "#,
            )
            .create();
        let _products_entities_mock_invalid_json = server
            .mock("POST", "/products")
            .match_request(|r| {
                let body = r.body().unwrap();
                let body_str = String::from_utf8(body.clone()).unwrap();
                if !body_str.contains("$representations") {
                    return false;
                }

                sonic_rs::from_slice::<sonic_rs::Value>(body).is_err()
            })
            .expect(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                "data": {
                  "_entities": [null]
                },
                "errors": [
                  { "message": "invalid json" }
                ]
              }
              "#,
            )
            .create();

        let res = router
            .send_graphql_request(
                "{ ad(id: \"1\") { id contactOptions { email } } }",
                None,
                None,
            )
            .await;

        accounts_mock.assert();
        products_query_mock.assert();

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "ad": {
              "id": "1",
              "contactOptions": null
            }
          }
        }
        "#);
    }

    async fn build_issue_966_router(host: &str) -> TestRouter<Started> {
        TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.966.graphql
                  query_planner:
                    allow_expose: true
                  override_subgraph_urls:
                    subgraphs:
                      labels:
                        url: "http://{host}/labels"
                      products:
                        url: "http://{host}/products"
                  "#
            ))
            .build()
            .start()
            .await
    }

    #[ntex::test]
    /// https://github.com/graphql-hive/router/issues/966
    async fn issue_966_custom_scalar_root_and_abstract_paths() {
        let mut server = mockito::Server::new_async().await;
        let router = build_issue_966_router(&server.host_with_port()).await;

        let labels_mock = server
            .mock("POST", "/labels")
            .match_request(|r| {
                let body = r.body().unwrap();
                let body_str = String::from_utf8(body.clone()).unwrap();

                body_str.contains("labels")
                    && body_str.contains("labelsArray")
                    && body_str.contains("labelsText")
                    && body_str.contains("labelsNumber")
                    && body_str.contains("labelsBool")
                    && body_str.contains("labelsNull")
                    && body_str.contains("abstractThing")
                    && body_str.contains("abstractThings")
                    && body_str.contains("catalog")
            })
            .expect(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"
                {
                  "data": {
                    "labels": {
                      "generic.learnMore.button\t": "Learn more"
                    },
                    "renamed": {
                      "generic.learnMore.button\t": "Learn more"
                    },
                    "labelsArray": [
                      "one",
                      {
                        "generic.learnMore.button\t": "Learn more"
                      },
                      1,
                      true,
                      null
                    ],
                    "labelsText": "plain text",
                    "labelsNumber": 42,
                    "labelsBool": true,
                    "labelsNull": null,
                    "catalog": {
                      "metadata": {
                        "nested.key\t": "nested value"
                      },
                      "renamedMetadata": {
                        "nested.key\t": "nested value"
                      },
                      "metadataList": [
                        {
                          "list.key\t": "list value"
                        },
                        [
                          "x",
                          {
                            "deep.key\t": "deep value"
                          }
                        ]
                      ]
                    },
                    "abstractThing": {
                      "__typename": "LabeledThing",
                      "metadata": {
                        "abstract.inline\t": "inline value"
                      }
                    },
                    "abstractThings": [
                      {
                        "__typename": "LabeledThing",
                        "metadata": {
                          "abstract.list\t": "first"
                        }
                      },
                      {
                        "__typename": "PlainThing"
                      }
                    ]
                  },
                  "extensions": {
                    "trace": {
                      "raw": {
                        "shouldStayStructured": true
                      }
                    }
                  }
                }
                "#,
            )
            .create();

        let res = router
            .send_graphql_request(
                r#"
                {
                  labels
                  renamed: labels
                  labelsArray
                  labelsText
                  labelsNumber
                  labelsBool
                  labelsNull
                  abstractThing {
                    __typename
                    ...AbstractMetadata
                  }
                  abstractThings {
                    __typename
                    ... on LabeledThing {
                      metadata
                    }
                  }
                  catalog {
                    metadata
                    renamedMetadata: metadata
                    metadataList
                  }
                }

                fragment AbstractMetadata on LabeledThing {
                  metadata
                }
                "#,
                None,
                None,
            )
            .await;

        labels_mock.assert();

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "labels": {
              "generic.learnMore.button\t": "Learn more"
            },
            "renamed": {
              "generic.learnMore.button\t": "Learn more"
            },
            "labelsArray": [
              "one",
              {
                "generic.learnMore.button\t": "Learn more"
              },
              1,
              true,
              null
            ],
            "labelsText": "plain text",
            "labelsNumber": 42,
            "labelsBool": true,
            "labelsNull": null,
            "abstractThing": {
              "__typename": "LabeledThing",
              "metadata": {
                "abstract.inline\t": "inline value"
              }
            },
            "abstractThings": [
              {
                "__typename": "LabeledThing",
                "metadata": {
                  "abstract.list\t": "first"
                }
              },
              {
                "__typename": "PlainThing"
              }
            ],
            "catalog": {
              "metadata": {
                "nested.key\t": "nested value"
              },
              "renamedMetadata": {
                "nested.key\t": "nested value"
              },
              "metadataList": [
                {
                  "list.key\t": "list value"
                },
                [
                  "x",
                  {
                    "deep.key\t": "deep value"
                  }
                ]
              ]
            }
          }
        }
        "#);
    }

    #[ntex::test]
    /// https://github.com/graphql-hive/router/issues/966
    async fn issue_966_custom_scalar_conditional_abstract_paths() {
        let mut server = mockito::Server::new_async().await;
        let router = build_issue_966_router(&server.host_with_port()).await;

        let labels_abstract_conditional_mock = server
            .mock("POST", "/labels")
            .match_request(|r| {
                let body = r.body().unwrap();
                let body_str = String::from_utf8(body.clone()).unwrap();

                body_str.contains("abstractThing")
                    && body_str.contains("$include")
                    && body_str.contains("$skip")
            })
            .expect(2)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"
                {
                  "data": {
                    "abstractThing": {
                      "__typename": "LabeledThing",
                      "metadata": {
                        "conditional.field\t": "field value"
                      },
                      "gatedMetadata": {
                        "conditional.fragment\t": "fragment value"
                      }
                    }
                  }
                }
                "#,
            )
            .create();

        let included_res = router
            .send_graphql_request(
                r#"
                query($include: Boolean!, $skip: Boolean!) {
                  abstractThing {
                    __typename
                    ... on LabeledThing {
                      metadata @skip(if: $skip) @include(if: $include)
                    }
                    ... on LabeledThing @skip(if: $skip) @include(if: $include) {
                      gatedMetadata: metadata
                    }
                  }
                }
                "#,
                Some(sonic_rs::json!({
                    "include": true,
                    "skip": false,
                })),
                None,
            )
            .await;

        let skipped_res = router
            .send_graphql_request(
                r#"
                query($include: Boolean!, $skip: Boolean!) {
                  abstractThing {
                    __typename
                    ... on LabeledThing {
                      metadata @skip(if: $skip) @include(if: $include)
                    }
                    ... on LabeledThing @skip(if: $skip) @include(if: $include) {
                      gatedMetadata: metadata
                    }
                  }
                }
                "#,
                Some(sonic_rs::json!({
                    "include": false,
                    "skip": false,
                })),
                None,
            )
            .await;

        labels_abstract_conditional_mock.assert();

        insta::assert_snapshot!(included_res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "abstractThing": {
              "__typename": "LabeledThing",
              "metadata": {
                "conditional.field\t": "field value"
              },
              "gatedMetadata": {
                "conditional.fragment\t": "fragment value"
              }
            }
          }
        }
        "#);

        insta::assert_snapshot!(skipped_res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "abstractThing": {
              "__typename": "LabeledThing"
            }
          }
        }
        "#);
    }

    #[ntex::test]
    /// https://github.com/graphql-hive/router/issues/966
    async fn issue_966_custom_scalar_direct_root_product_field() {
        let mut server = mockito::Server::new_async().await;
        let router = build_issue_966_router(&server.host_with_port()).await;

        let product_query_mock = server
            .mock("POST", "/products")
            .match_request(|r| {
                let body = r.body().unwrap();
                let body_str = String::from_utf8(body.clone()).unwrap();

                body_str.contains("product(id:") && !body_str.contains("_entities")
            })
            .expect(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"
                {
                  "data": {
                    "product": {
                      "id": "p1",
                      "metadata": {
                        "entity.root\t": "entity root value"
                      }
                    }
                  }
                }
                "#,
            )
            .create();

        let res = router
            .send_graphql_request(
                r#"
                {
                  product(id: "p1") {
                    id
                    metadata
                    renamedMetadata: metadata
                  }
                }
                "#,
                None,
                None,
            )
            .await;

        product_query_mock.assert();

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "product": {
              "id": "p1",
              "metadata": {
                "entity.root\t": "entity root value"
              },
              "renamedMetadata": null
            }
          }
        }
        "#);
    }

    #[ntex::test]
    /// https://github.com/graphql-hive/router/issues/966
    async fn issue_966_custom_scalar_single_entity_fetch() {
        let mut server = mockito::Server::new_async().await;
        let router = build_issue_966_router(&server.host_with_port()).await;

        let labels_product_ref_mock = server
            .mock("POST", "/labels")
            .match_request(|r| {
                let body = r.body().unwrap();
                let body_str = String::from_utf8(body.clone()).unwrap();

                body_str.contains("productRef(id:") && !body_str.contains("first:")
            })
            .expect(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"
                {
                  "data": {
                    "productRef": {
                      "__typename": "Product",
                      "id": "p1"
                    }
                  }
                }
                "#,
            )
            .create();

        let product_entities_single_mock = server
            .mock("POST", "/products")
            .match_request(|r| {
                let body = r.body().unwrap();
                let body_str = String::from_utf8(body.clone()).unwrap();

                body_str.contains("_entities")
                    && body_str.contains("$representations")
                    && !body_str.contains("_e0")
            })
            .expect(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"
                {
                  "data": {
                    "_entities": [
                      {
                        "metadata": {
                          "entity.root\t": "entity root value"
                        },
                        "renamedMetadata": {
                          "entity.root\t": "entity root value"
                        }
                      }
                    ]
                  }
                }
                "#,
            )
            .create();

        let res = router
            .send_graphql_request(
                r#"
                {
                  productRef(id: "p1") {
                    id
                    metadata
                    renamedMetadata: metadata
                  }
                }
                "#,
                None,
                None,
            )
            .await;

        labels_product_ref_mock.assert();
        product_entities_single_mock.assert();

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "productRef": {
              "id": "p1",
              "metadata": {
                "entity.root\t": "entity root value"
              },
              "renamedMetadata": {
                "entity.root\t": "entity root value"
              }
            }
          }
        }
        "#);
    }

    #[ntex::test]
    /// https://github.com/graphql-hive/router/issues/966
    async fn issue_966_custom_scalar_batched_entity_fetch() {
        let mut server = mockito::Server::new_async().await;
        let router = build_issue_966_router(&server.host_with_port()).await;

        let labels_product_ref_batch_mock = server
            .mock("POST", "/labels")
            .match_request(|r| {
                let body = r.body().unwrap();
                let body_str = String::from_utf8(body.clone()).unwrap();

                body_str.contains("first:productRef(") && body_str.contains("second:productRef(")
            })
            .expect(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"
                {
                  "data": {
                    "first": {
                      "__typename": "Product",
                      "id": "p1"
                    },
                    "second": {
                      "__typename": "Product",
                      "id": "p2"
                    }
                  }
                }
                "#,
            )
            .create();

        let product_entities_mock = server
            .mock("POST", "/products")
            .match_request(|r| {
                let body = r.body().unwrap();
                let body_str = String::from_utf8(body.clone()).unwrap();

                body_str.contains("_entities")
                    && body_str.contains("_e0")
                    && body_str.contains("_e1")
            })
            .expect(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"
                {
                  "data": {
                    "_e0": [
                      {
                        "metadata": {
                          "batch.one\t": "first"
                        }
                      }
                    ],
                    "_e1": [
                      {
                        "renamedMetadata": {
                          "batch.two\t": "second"
                        }
                      }
                    ]
                  }
                }
                "#,
            )
            .create();

        let res = router
            .send_graphql_request(
                r#"
                {
                  first: productRef(id: "p1") {
                    metadata
                  }
                  second: productRef(id: "p2") {
                    renamedMetadata: metadata
                  }
                }
                "#,
                None,
                None,
            )
            .await;

        labels_product_ref_batch_mock.assert();
        product_entities_mock.assert();

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "first": {
              "metadata": {
                "batch.one\t": "first"
              }
            },
            "second": {
              "renamedMetadata": {
                "batch.two\t": "second"
              }
            }
          }
        }
        "#);
    }

    #[ntex::test]
    // Reproduces a bug where batched entity fetches were built from nullable list
    // items without filtering out `null` values.
    async fn batch_fetch_skips_null_source_entities() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.batch-null-entity.graphql
                  override_subgraph_urls:
                    subgraphs:
                      inventory:
                        url: "http://{host}/inventory"
                      products:
                        url: "http://{host}/products"
                  "#
            ))
            .build()
            .start()
            .await;

        let products_mock = server
            .mock("POST", "/products")
            .match_request(|r| {
                let body = r.body().unwrap();
                let body_str = std::str::from_utf8(&body).unwrap();

                body_str.contains("products") && body_str.contains("topProducts")
            })
            .expect(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"
                {
                  "data": {
                    "products": [
                      { "__typename": "Product", "upc": "1", "price": 100, "weight": 1 },
                      { "__typename": "Product", "upc": "2", "price": 200, "weight": 2 },
                      null
                    ],
                    "topProducts": [
                      { "__typename": "Product", "upc": "3" }
                    ]
                  }
                }
                "#,
            )
            .create();

        let inventory_mock = server
            .mock("POST", "/inventory")
            .match_request(|r| {
                let body = r.body().unwrap();
                let body_str = std::str::from_utf8(&body).unwrap();

                body_str.contains("_entities")
                    && body_str.contains("_e0")
                    && body_str.contains("_e1")
            })
            .expect(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"
                {
                  "data": {
                    "_e0": [
                      { "shippingEstimate": 10 },
                      { "shippingEstimate": 20 }
                    ],
                    "_e1": [
                      { "inStock": true }
                    ]
                  }
                }
                "#,
            )
            .create();

        let res = router
            .send_graphql_request(
                r#"
                {
                  products {
                    shippingEstimate
                  }
                  topProducts {
                    inStock
                  }
                }
                "#,
                None,
                None,
            )
            .await;

        products_mock.assert();
        inventory_mock.assert();

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "products": [
              {
                "shippingEstimate": 10
              },
              {
                "shippingEstimate": 20
              },
              null
            ],
            "topProducts": [
              {
                "inStock": true
              }
            ]
          }
        }
        "#);
    }

    #[ntex::test]
    /// https://github.com/graphql-hive/router/issues/1099
    ///
    /// When an entity's `@key` is set to only `__typename` (use case is singleton that lives on another subgraph),
    /// them the executor must still execute the `_entities` fetch call to the subgraph.
    ///
    /// Previously the representation projection skipped `__typename`, leading to an empty representation,
    /// and no fetch call was made.
    /// This happened because `__typename` has special handling in the representation projection
    /// that bypassed the standard field projection logic.
    async fn issue_1099_entities_fetch_with_only_typename_key() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.1099.graphql
                  query_planner:
                    allow_expose: true
                  override_subgraph_urls:
                    subgraphs:
                      warehouse:
                        url: "http://{host}/warehouse"
                      reviews:
                        url: "http://{host}/reviews"
                  "#
            ))
            .build()
            .start()
            .await;

        // Step 1: warehouse returns catalogEntry { __typename, sku }
        let warehouse_mock = server
            .mock("POST", "/warehouse")
            .match_request(|r| {
                let body = String::from_utf8(r.body().unwrap().clone()).unwrap();
                body.contains("catalogEntry")
            })
            .expect(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                  "data": {
                    "catalogEntry": { "__typename": "CatalogEntry", "sku": "SKU-REPRO-001" }
                  }
                }"#,
            )
            .create();

        // Step 2: reviews must receive the _entities fetch built from a
        // representation whose only key field is __typename.
        let reviews_mock = server
            .mock("POST", "/reviews")
            .match_request(|r| {
                let body = String::from_utf8(r.body().unwrap().clone()).unwrap();
                body.contains("_entities") && body.contains("$representations")
            })
            .expect(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{
                  "data": {
                    "_entities": [
                      { "__typename": "CatalogEntry", "rating": { "score": 42 } }
                    ]
                  }
                }"#,
            )
            .create();

        let res = router
            .send_graphql_request("{ catalogEntry { sku rating { score } } }", None, None)
            .await;

        warehouse_mock.assert();
        reviews_mock.assert();

        // The core thing here is `rating` field - if `__typename` is not written in projections, `rating` is `null`
        // becuase no fetch is made (and the previous assertion has failed)
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "catalogEntry": {
              "sku": "SKU-REPRO-001",
              "rating": {
                "score": 42
              }
            }
          }
        }
        "#);
    }

    #[ntex::test]
    /// Inline string arguments must be re-escaped per the GraphQL spec when
    /// the router emits the operation to a subgraph. A value such as
    /// `"\"quoted\""` is decoded to `"quoted"` while parsing the incoming
    /// operation; if it is re-emitted bare, the subgraph receives the invalid
    /// literal `payload: ""quoted""`.
    async fn escape_inline_string_arguments_for_subgraph() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.escape-string-arguments.graphql
                  # keeps the value inline, it would go as a variable otherwise
                  query_planner:
                    arguments_to_variables: false
                  override_subgraph_urls:
                    subgraphs:
                      entries:
                        url: "http://{host}/entries"
                  "#
            ))
            .build()
            .start()
            .await;

        let entries_mock = server
            .mock("POST", "/entries")
            .match_request(|r| {
                use sonic_rs::JsonValueTrait;

                let body = r.body().unwrap();
                let body_str = String::from_utf8(body.clone()).unwrap();

                let parsed: sonic_rs::Value =
                    sonic_rs::from_slice(body).expect("subgraph body must be valid JSON");
                let query = parsed
                    .get(&"query")
                    .and_then(|v| v.as_str().map(|s| s.to_string()))
                    .expect("subgraph body must contain a `query` string")
                    .replace(": ", ":");

                let has_escaped = query.contains(r#"payload:"\"quoted\"""#);
                let has_unescaped = query.contains(r#"payload:""quoted"""#);

                assert!(
                    has_escaped,
                    "expected escaped string literal in subgraph query, got: {body_str}"
                );
                assert!(
                    !has_unescaped,
                    "subgraph query must not contain unescaped quotes, got: {body_str}"
                );

                true
            })
            .expect(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"
                {
                  "data": {
                    "writeEntry": { "id": "primary" }
                  }
                }
                "#,
            )
            .create();

        let res = router
            .send_graphql_request(
                r#"
                mutation {
                  writeEntry(
                    bucket: "primary"
                    attempt: 1
                    entries: [
                      {
                        upsert: {
                          schemaKey: "Entry"
                          attributes: [
                            { key: "field-1", payload: "\"quoted\"" }
                          ]
                        }
                      }
                    ]
                  ) {
                    id
                  }
                }
                "#,
                None,
                None,
            )
            .await;

        entries_mock.assert();

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "writeEntry": {
              "id": "primary"
            }
          }
        }
        "#);
    }

    #[ntex::test]
    /// https://github.com/graphql-hive/router/issues/1154
    ///
    /// Per the GraphQL spec (Handling Field Errors), when a non-null field
    /// errors, the `null` must bubble up to the nearest nullable ancestor. For a
    /// non-null *root* field with no nullable ancestor, the `null` propagates all
    /// the way to `data`, so the response must be `"data": null`.
    async fn non_null_root_field_error_propagates_to_data() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let subgraphs_url = subgraphs.url();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.non-null-root-field.graphql
                  error_masking:
                    all:
                      enabled: false
                  override_subgraph_urls:
                    subgraphs:
                      accounts:
                        url: "{subgraphs_url}/accounts"
                  "#
            ))
            .build()
            .start()
            .await;

        // Nullable root field that errors: `null` stays on the field, `data` is
        // still an object.
        let nullable_res = router
            .send_graphql_request("{ nullableFieldThatErrors }", None, None)
            .await;
        assert!(nullable_res.status().is_success(), "Expected 200 OK");
        insta::assert_snapshot!(nullable_res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "nullableFieldThatErrors": null
          },
          "errors": [
            {
              "message": "nullableFieldThatErrors always fails",
              "locations": [
                {
                  "line": 1,
                  "column": 2
                }
              ],
              "path": [
                "nullableFieldThatErrors"
              ],
              "extensions": {
                "code": "DOWNSTREAM_SERVICE_ERROR",
                "service": "accounts"
              }
            }
          ]
        }
        "#);

        // Nested nullable field that errors: `null` stays on the nested field, `data` is
        // still an object.
        let nullable_nested_res = router
            .send_graphql_request("{ nullableNested { fieldThatErrors } }", None, None)
            .await;
        assert!(nullable_nested_res.status().is_success(), "Expected 200 OK");
        insta::assert_snapshot!(nullable_nested_res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "nullableNested": {
              "fieldThatErrors": null
            }
          },
          "errors": [
            {
              "message": "NullableNested.fieldThatErrors always fails",
              "extensions": {
                "code": "DOWNSTREAM_SERVICE_ERROR",
                "service": "accounts"
              }
            }
          ]
        }
        "#);

        // Non-null root field that errors: `null` must bubble all the way up to
        // `data`, so `data` itself becomes `null`.
        let non_null_res = router
            .send_graphql_request("{ nonNullFieldThatErrors }", None, None)
            .await;
        assert!(non_null_res.status().is_success(), "Expected 200 OK");
        insta::assert_snapshot!(non_null_res.json_body_string_pretty().await, @r#"
        {
          "data": null,
          "errors": [
            {
              "message": "nonNullFieldThatErrors always fails",
              "locations": [
                {
                  "line": 1,
                  "column": 2
                }
              ],
              "path": [
                "nonNullFieldThatErrors"
              ],
              "extensions": {
                "code": "DOWNSTREAM_SERVICE_ERROR",
                "service": "accounts"
              }
            }
          ]
        }
        "#);

        // Non-null, nested field that errors: `null` must bubble all the way up.
        let non_null_res = router
            .send_graphql_request("{ nonNullNested { fieldThatErrors } }", None, None)
            .await;
        assert!(non_null_res.status().is_success(), "Expected 200 OK");
        insta::assert_snapshot!(non_null_res.json_body_string_pretty().await, @r#"
        {
          "data": null,
          "errors": [
            {
              "message": "NonNullNested.fieldThatErrors always fails",
              "locations": [
                {
                  "line": 1,
                  "column": 16
                }
              ],
              "path": [
                "nonNullNested",
                "fieldThatErrors"
              ],
              "extensions": {
                "code": "DOWNSTREAM_SERVICE_ERROR",
                "service": "accounts"
              }
            }
          ]
        }
        "#);
    }

    #[ntex::test]
    /// Confirms error + null propagation lands at the nearest nullable position, per the
    /// GraphQL spec (Handling Field Errors), across three nullability chains.
    async fn error_and_null_propagation() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.error-and-null-propagation.graphql
                  error_masking:
                    all:
                      enabled: false
                  override_subgraph_urls:
                    subgraphs:
                      accounts:
                        url: "http://{host}/accounts"
                  "#
            ))
            .build()
            .start()
            .await;

        // Helper: a subgraph mock for one chain that returns `c: null` + a field error.
        let mut mock_chain = |chain: &str| {
            let chain = chain.to_string();
            server
                .mock("POST", "/accounts")
                .match_request(move |r| {
                    String::from_utf8(r.body().unwrap().clone())
                        .unwrap()
                        .contains(&chain)
                })
                .with_status(200)
                .with_header("content-type", "application/json")
        };

        let _m1 = mock_chain("chain1")
            .with_body(
                r#"{"data":{"chain1":{"b":{"c":null}}},
                    "errors":[{"message":"c failed","path":["chain1","b","c"]}]}"#,
            )
            .create();
        let _m2 = mock_chain("chain2")
            .with_body(
                r#"{"data":{"chain2":{"b":{"c":null}}},
                    "errors":[{"message":"c failed","path":["chain2","b","c"]}]}"#,
            )
            .create();
        let _m3 = mock_chain("chain3")
            .with_body(
                r#"{"data":{"chain3":{"b":{"c":null}}},
                    "errors":[{"message":"c failed","path":["chain3","b","c"]}]}"#,
            )
            .create();

        // Chain 1: nullable -> non-null -> nullable. The leaf `c` is nullable, so its
        // `null` stays put — nothing propagates.
        let res1 = router
            .send_graphql_request("{ chain1 { b { c } } }", None, None)
            .await;
        insta::assert_snapshot!(res1.json_body_string_pretty().await, @r#"
        {
          "data": {
            "chain1": {
              "b": {
                "c": null
              }
            }
          },
          "errors": [
            {
              "message": "c failed",
              "path": [
                "chain1",
                "b",
                "c"
              ],
              "extensions": {
                "code": "DOWNSTREAM_SERVICE_ERROR",
                "service": "accounts"
              }
            }
          ]
        }
        "#);

        // Chain 2: non-null -> non-null -> non-null. The leaf `c` is Non-Null, so its
        // `null` bubbles up through every non-null level, all the way to `data`.
        let res2 = router
            .send_graphql_request("{ chain2 { b { c } } }", None, None)
            .await;
        insta::assert_snapshot!(res2.json_body_string_pretty().await, @r#"
        {
          "data": null,
          "errors": [
            {
              "message": "c failed",
              "path": [
                "chain2",
                "b",
                "c"
              ],
              "extensions": {
                "code": "DOWNSTREAM_SERVICE_ERROR",
                "service": "accounts"
              }
            }
          ]
        }
        "#);

        // Chain 3: non-null -> nullable -> non-null. The leaf `c` is non-null and bubbles,
        // but stops at the nearest nullable ancestor `b`, preserving `chain3`/`data` as-is.
        let res3 = router
            .send_graphql_request("{ chain3 { b { c } } }", None, None)
            .await;
        insta::assert_snapshot!(res3.json_body_string_pretty().await, @r#"
        {
          "data": {
            "chain3": {
              "b": null
            }
          },
          "errors": [
            {
              "message": "c failed",
              "path": [
                "chain3",
                "b",
                "c"
              ],
              "extensions": {
                "code": "DOWNSTREAM_SERVICE_ERROR",
                "service": "accounts"
              }
            }
          ]
        }
        "#);
    }

    #[ntex::test]
    /// https://github.com/graphql-hive/router/issues/1110
    ///
    /// When an entity is fails to resolve, then executor must not leave Non-Null fields as `null`.
    ///
    /// Here, `orders` provides only `user.id`; `users` returns `null` for the entity, so
    /// `User.email: String!` has no value.
    ///
    /// That `null` must go up through `user: User!` and `orders: [Order!]!`, collapsing `data` to `null`.
    async fn issue_1110_unresolved_entity_non_null_propagation() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.1110.graphql
                  override_subgraph_urls:
                    subgraphs:
                      orders:
                        url: "http://{host}/orders"
                      users:
                        url: "http://{host}/users"
                  "#
            ))
            .build()
            .start()
            .await;

        // `orders` resolves the order and provides only the user's key.
        let _orders = server
            .mock("POST", "/orders")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"data":{"orders":[{"id":"1","user":{"__typename":"User","id":"5"}}]}}"#)
            .create();

        // `users` cannot resolve the referenced entity, so it returns `null` for it.
        let _users = server
            .mock("POST", "/users")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"data":{"_entities":[null]}}"#)
            .create();

        let res = router
            .send_graphql_request("{ orders { id user { id name email } } }", None, None)
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        // `email: String!` is `null`, so it bubbles `email -> user -> Order`, then all the way up to `data`.
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": null,
          "errors": [
            {
              "message": "Cannot return null for non-nullable field User.email.",
              "path": [
                "orders",
                0,
                "user",
                "email"
              ],
              "extensions": {
                "code": "NON_NULL_VIOLATION"
              }
            }
          ]
        }
        "#);
    }

    #[ntex::test]
    /// Same as above, but `users` says why the entity is null: its error is the one the client
    /// gets, at the client's path, and the null needs no error of its own.
    async fn subgraph_error_explains_the_null() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.1110.graphql
                  override_subgraph_urls:
                    subgraphs:
                      orders:
                        url: "http://{host}/orders"
                      users:
                        url: "http://{host}/users"
                  "#
            ))
            .build()
            .start()
            .await;

        let _orders = server
            .mock("POST", "/orders")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"data":{"orders":[{"id":"1","user":{"__typename":"User","id":"5"}}]}}"#)
            .create();
        let _users = server
            .mock("POST", "/users")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"data":{"_entities":[null]},"errors":[{"message":"no such user","path":["_entities",0,"email"]}]}"#,
            )
            .create();

        let res = router
            .send_graphql_request("{ orders { id user { id name email } } }", None, None)
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");

        let body: serde_json::Value = serde_json::from_str(&res.string_body().await).unwrap();
        assert_eq!(body["data"], serde_json::Value::Null, "{body}");
        // the message is masked, the code says it's the subgraph's
        let errors = body["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1, "{body}");
        assert_eq!(
            errors[0]["extensions"]["code"], "DOWNSTREAM_SERVICE_ERROR",
            "{body}"
        );
        assert_eq!(
            errors[0]["path"],
            serde_json::json!(["orders", 0, "user", "email"]),
            "{body}"
        );
    }

    #[ntex::test]
    /// null propagation for nested lists.
    ///
    /// `grid: [[Int!]]` has a nullable outer
    /// element but a Non-Null inner element.
    ///
    /// A `null` inside an inner list bubbles to that inner list (non-null),
    /// but the outer list keeps it because its own element is nullable.
    async fn nested_list_null_propagation() {
        use crate::testkit::mock_subgraphs::mock_subgraphs;
        use serde_json::json;

        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mock_subgraphs(json!({
                "accounts": {
                    "query": {
                        "grid": [[1, null], [2, 3]]
                    }
                }
            })))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.error-and-null-propagation.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let res = router.send_graphql_request("{ grid }", None, None).await;
        assert!(res.status().is_success(), "Expected 200 OK");
        // `[1, null]`: the `null` is a Non-Null inner element -> the inner list collapses
        // to `null`. The outer list's element is nullable, so that `null` stays in place.
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "grid": [
              null,
              [
                2,
                3
              ]
            ]
          },
          "errors": [
            {
              "message": "Cannot return null for non-nullable field Query.grid.",
              "path": [
                "grid",
                0,
                1
              ],
              "extensions": {
                "code": "NON_NULL_VIOLATION"
              }
            }
          ]
        }
        "#);
    }

    #[ntex::test]
    /// A field error inside a fully Non-Null nested list (`[[Int!]!]!`) bubbles up through
    /// every level — the inner list, the outer list, and the Non-Null field — collapsing
    /// `data` itself.
    async fn nested_list_error_propagates_to_data() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.error-and-null-propagation.graphql
                  error_masking:
                    all:
                      enabled: false
                  override_subgraph_urls:
                    subgraphs:
                      accounts:
                        url: "http://{host}/accounts"
                  "#
            ))
            .build()
            .start()
            .await;

        // `matrix[0][1]` is `null` at a Non-Null `Int!`, reported with a field error.
        let _m = server
            .mock("POST", "/accounts")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"data":{"matrix":[[1,null]]},
                    "errors":[{"message":"matrix element failed","path":["matrix",0,1]}]}"#,
            )
            .create();

        let res = router.send_graphql_request("{ matrix }", None, None).await;
        assert!(res.status().is_success(), "Expected 200 OK");
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": null,
          "errors": [
            {
              "message": "matrix element failed",
              "path": [
                "matrix",
                0,
                1
              ],
              "extensions": {
                "code": "DOWNSTREAM_SERVICE_ERROR",
                "service": "accounts"
              }
            }
          ]
        }
        "#);
    }

    #[ntex::test]
    /// A field typed `[[[Int]!]]`: the middle list's element is Non-Null while the outer
    /// list's element is nullable. A `null` middle element bubbles to its middle list, but
    /// the outer list keeps that `null` (its own element is nullable).
    async fn triple_nested_list_null_propagation() {
        use crate::testkit::mock_subgraphs::mock_subgraphs;
        use serde_json::json;

        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mock_subgraphs(json!({
                "accounts": {
                    "query": {
                        // `[[1], null]`: the `null` is a Non-Null middle element (`[Int]!`).
                        "cube": [[[1], null], [[2]]]
                    }
                }
            })))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.error-and-null-propagation.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let res = router.send_graphql_request("{ cube }", None, None).await;
        assert!(res.status().is_success(), "Expected 200 OK");
        // The `null` bubbles to its middle list (`[[1], null]` -> `null`), but the outer
        // list keeps it because the outer element is nullable.
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "cube": [
              null,
              [
                [
                  2
                ]
              ]
            ]
          },
          "errors": [
            {
              "message": "Cannot return null for non-nullable field Query.cube.",
              "path": [
                "cube",
                0,
                1
              ],
              "extensions": {
                "code": "NON_NULL_VIOLATION"
              }
            }
          ]
        }
        "#);
    }

    #[ntex::test]
    /// Null propagation through a Federation `_entities` fetch. `Product.measurements`
    /// (`[[Int!]!]!`) is resolved in the `metrics` subgraph; one entity comes back with a
    /// `null` inner element. After the entity merge, that `null` must bubble up through the
    /// nested Non-Null list to the whole `Product`. Because the `products` list element is
    /// nullable, the collapsed product becomes `null` and its sibling survives.
    async fn entity_nested_list_null_propagation() {
        use crate::testkit::mock_subgraphs::mock_subgraphs;
        use serde_json::json;

        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mock_subgraphs(json!({
                "products": {
                    "query": {
                        "products": [
                            { "__typename": "Product", "id": "1" },
                            { "__typename": "Product", "id": "2" }
                        ]
                    }
                },
                "metrics": {
                    "entities": [
                        // Product 1 has a `null` at a Non-Null inner element (`Int!`).
                        { "__typename": "Product", "id": "1", "measurements": [[1, null]] },
                        { "__typename": "Product", "id": "2", "measurements": [[2, 3]] }
                    ]
                }
            })))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.entity-list-propagation.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ products { id measurements } }", None, None)
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        // Product 1's `null` bubbles `Int! -> inner list -> outer list -> measurements ->
        // Product`, collapsing it to `null` (kept, since the list element is nullable).
        // Product 2 is unaffected.
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "products": [
              null,
              {
                "id": "2",
                "measurements": [
                  [
                    2,
                    3
                  ]
                ]
              }
            ]
          },
          "errors": [
            {
              "message": "Cannot return null for non-nullable field Product.measurements.",
              "path": [
                "products",
                0,
                "measurements",
                0,
                1
              ],
              "extensions": {
                "code": "NON_NULL_VIOLATION"
              }
            }
          ]
        }
        "#);

        let res = router
            .send_graphql_request("{ productsNoNulls { id measurements } }", None, None)
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        // the mock has no `productsNoNulls`, so the non-null root field is missing and `data`
        // goes null, with the error pointing at that field
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": null,
          "errors": [
            {
              "message": "Cannot return null for non-nullable field Query.productsNoNulls.",
              "path": [
                "productsNoNulls"
              ],
              "extensions": {
                "code": "NON_NULL_VIOLATION"
              }
            }
          ]
        }
        "#);
    }

    #[ntex::test]
    async fn union_shared_field_different_selections() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.union-shared-field.graphql
                  override_subgraph_urls:
                    subgraphs:
                      a:
                        url: "http://{host}/a"
                  "#
            ))
            .build()
            .start()
            .await;

        let _a = server
            .mock("POST", "/a")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"data":{"payloads":[
                    {"__typename":"ApprovalFlowCreated","order":{"id":"1"}},
                    {"__typename":"ApprovalFlowCompleted","order":{"id":"2"}}
                ]}}"#,
            )
            .create();

        let res = router
            .send_graphql_request(
                r#"{
                  payloads {
                    __typename
                    ... on ApprovalFlowCreated { order { id } }
                    ... on ApprovalFlowRejected { order { id version orderNumber } }
                    ... on ApprovalFlowCompleted { order { id } }
                  }
                }"#,
                None,
                None,
            )
            .await;
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "payloads": [
              {
                "__typename": "ApprovalFlowCreated",
                "order": {
                  "id": "1"
                }
              },
              {
                "__typename": "ApprovalFlowCompleted",
                "order": {
                  "id": "2"
                }
              }
            ]
          }
        }
        "#);
    }

    #[ntex::test]
    /// https://github.com/graphql-hive/router/pull/1166
    ///
    /// A union (`SearchResult`) whose members share the response key `chain` but select
    /// different sub-fields per branch: `Collection`/`CurrencyV2` pick `chain { identifier }`
    /// while `Item` picks `chain { arch }` (and `Chain.arch` is Non-Null). The `arch`
    /// selection must NOT leak into the `Collection`/`CurrencyV2` projections — otherwise
    /// its missing value bubbles up (Non-Null) and collapses the response to `data: null`.
    async fn issue_1166_disjoint_fragments_shared_field() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.1166-disjoint-fragments.graphql
                  override_subgraph_urls:
                    subgraphs:
                      a:
                        url: "http://{host}/a"
                  "#
            ))
            .build()
            .start()
            .await;

        let _a = server
            .mock("POST", "/a")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"data":{"searchUniversal":[
                    {"__typename":"Collection","chain":{"identifier":"c1"}},
                    {"__typename":"CurrencyV2","chain":{"identifier":"cur1"}},
                    {"__typename":"Item","chain":{"arch":"x86"}}
                ]}}"#,
            )
            .create();

        let res = router
            .send_graphql_request(
                r#"{
                  searchUniversal {
                    __typename
                    ... on Collection { chain { identifier } }
                    ... on CurrencyV2 { chain { identifier } }
                    ... on Item { chain { arch } }
                  }
                }"#,
                None,
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "searchUniversal": [
              {
                "__typename": "Collection",
                "chain": {
                  "identifier": "c1"
                }
              },
              {
                "__typename": "CurrencyV2",
                "chain": {
                  "identifier": "cur1"
                }
              },
              {
                "__typename": "Item",
                "chain": {
                  "arch": "x86"
                }
              }
            ]
          }
        }
        "#);
    }

    #[ntex::test]
    /// Overlapping (not disjoint) type guards sharing a response key. `meta` is selected
    /// under `... on Article` (`{ title }`) and under the interface `... on HasMeta`
    /// (`{ wordCount }`); the guards overlap on `Article`. The `Article`-only `title`
    /// (Non-Null) must NOT leak into the `Video` branch — otherwise its missing value
    /// bubbles and collapses the response.
    async fn interface_overlapping_guards_shared_field() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.interface-shared-field.graphql
                  override_subgraph_urls:
                    subgraphs:
                      a:
                        url: "http://{host}/a"
                  "#
            ))
            .build()
            .start()
            .await;

        let _a = server
            .mock("POST", "/a")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"data":{"search":[
                    {"__typename":"Article","meta":{"title":"T","wordCount":100}},
                    {"__typename":"Video","meta":{"wordCount":50}}
                ],"searchMeta":[
                    {"__typename":"Article","meta":{"title":"T","wordCount":100}},
                    {"__typename":"Video","meta":{"wordCount":50}}
                ]}}"#,
            )
            .create();

        let res = router
            .send_graphql_request(
                r#"{
                  search {
                    __typename
                    ... on Article { meta { title } }
                    ... on HasMeta { meta { wordCount } }
                  }
                  searchMeta {
                    __typename
                    ... on Article { meta { title } }
                    ... on HasMeta { meta { wordCount } }
                  }
                }"#,
                None,
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        // Both fields scope `meta` per concrete type: `Article` (in both the `Article` and
        // `HasMeta` scopes) gets `{ title, wordCount }`, `Video` (only `HasMeta`) gets just
        // `{ wordCount }` — `title` never leaks. `searchMeta` (interface parent, where
        // `... on HasMeta` inlines to an implicit "any type" guard) resolves the same way.
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "search": [
              {
                "__typename": "Article",
                "meta": {
                  "title": "T",
                  "wordCount": 100
                }
              },
              {
                "__typename": "Video",
                "meta": {
                  "wordCount": 50
                }
              }
            ],
            "searchMeta": [
              {
                "__typename": "Article",
                "meta": {
                  "title": "T",
                  "wordCount": 100
                }
              },
              {
                "__typename": "Video",
                "meta": {
                  "wordCount": 50
                }
              }
            ]
          }
        }
        "#);
    }

    #[ntex::test]
    /// Nested abstract types: an interface field (`Book.related: Item`) that itself returns
    /// an interface, with fragments at both levels. Each level must resolve and scope by the
    /// concrete `__typename` — the inner `Movie` must get `runtime` (not the sibling
    /// `... on Book { title }`).
    async fn nested_abstract_type_resolution() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.nested-abstract.graphql
                  override_subgraph_urls:
                    subgraphs:
                      a:
                        url: "http://{host}/a"
                  "#
            ))
            .build()
            .start()
            .await;

        let _a = server
            .mock("POST", "/a")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"data":{"items":[
                    {"__typename":"Book","id":"b1","title":"GoT",
                     "related":{"__typename":"Movie","id":"m1","runtime":120}},
                    {"__typename":"Movie","id":"m2","runtime":90}
                ]}}"#,
            )
            .create();

        let res = router
            .send_graphql_request(
                r#"{
                  items {
                    __typename
                    ... on Book {
                      title
                      related {
                        __typename
                        ... on Book { title }
                        ... on Movie { runtime }
                      }
                    }
                    ... on Movie { runtime }
                  }
                }"#,
                None,
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "items": [
              {
                "__typename": "Book",
                "title": "GoT",
                "related": {
                  "__typename": "Movie",
                  "runtime": 120
                }
              },
              {
                "__typename": "Movie",
                "runtime": 90
              }
            ]
          }
        }
        "#);
    }

    #[ntex::test]
    /// A fragment that validates as a possible spread but does NOT apply to the runtime type:
    /// `... on Movie { special }` (`special: String!`) against a `Book` object. Its fields —
    /// including the Non-Null `special` — must be silently skipped, NOT treated as a missing
    /// Non-Null that bubbles. The `Book` must survive.
    async fn fragment_validates_but_does_not_apply() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.nested-abstract.graphql
                  override_subgraph_urls:
                    subgraphs:
                      a:
                        url: "http://{host}/a"
                  "#
            ))
            .build()
            .start()
            .await;

        let _a = server
            .mock("POST", "/a")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"data":{"items":[
                    {"__typename":"Book","id":"b1"},
                    {"__typename":"Movie","id":"m2","special":"x"}
                ]}}"#,
            )
            .create();

        let res = router
            .send_graphql_request(
                r#"{
                  items {
                    __typename
                    id
                    ... on Movie { special }
                  }
                }"#,
                None,
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        // `Book` doesn't match `... on Movie`, so `special` (Non-Null) is not collected for it
        // and must not bubble — the `Book` survives with just its interface fields.
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "items": [
              {
                "__typename": "Book",
                "id": "b1"
              },
              {
                "__typename": "Movie",
                "id": "m2",
                "special": "x"
              }
            ]
          }
        }
        "#);
    }

    #[ntex::test]
    /// Distributed union: subgraph A owns `feed` and resolves each member's `__typename` + key
    /// (`id`); subgraph B owns the type-specific fields (`Photo.caption`, `Video.duration`).
    /// The router must issue per-concrete-type `_entities` fetches to B and merge them back by
    /// `__typename`, so each member gets exactly its own fields.
    async fn distributed_union_per_type_entity_fetch() {
        use crate::testkit::mock_subgraphs::mock_subgraphs;
        use serde_json::json;

        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mock_subgraphs(json!({
                "a": {
                    "query": {
                        "feed": [
                            { "__typename": "Photo", "id": "p1" },
                            { "__typename": "Video", "id": "v1" },
                            { "__typename": "Photo", "id": "p2" }
                        ]
                    }
                },
                "b": {
                    "entities": [
                        { "__typename": "Photo", "id": "p1", "caption": "sunset" },
                        { "__typename": "Video", "id": "v1", "duration": 120 },
                        { "__typename": "Photo", "id": "p2", "caption": "beach" }
                    ]
                }
            })))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.distributed-union.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"{
                  feed {
                    __typename
                    ... on Photo { caption }
                    ... on Video { duration }
                  }
                }"#,
                None,
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "feed": [
              {
                "__typename": "Photo",
                "caption": "sunset"
              },
              {
                "__typename": "Video",
                "duration": 120
              },
              {
                "__typename": "Photo",
                "caption": "beach"
              }
            ]
          }
        }
        "#);
    }

    #[ntex::test]
    /// Abstract-type entities with a Non-Null field erroring in one member. Subgraph B's
    /// `_entities` returns `null` for `Photo.caption` (`String!`) on one entity. That `null`
    /// must bubble up through the Non-Null leaf, collapsing the `Photo`. Because `feedNullable`
    /// has a nullable element (`[Media]!`), the collapsed member survives as `null` and its
    /// siblings (including the other `Photo`) remain intact.
    async fn abstract_entities_nonnull_error_propagation() {
        use crate::testkit::mock_subgraphs::mock_subgraphs;
        use serde_json::json;

        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mock_subgraphs(json!({
                "a": {
                    "query": {
                        "feedNullable": [
                            { "__typename": "Photo", "id": "p1" },
                            { "__typename": "Video", "id": "v1" },
                            { "__typename": "Photo", "id": "p2" }
                        ]
                    }
                },
                "b": {
                    "entities": [
                        // p1's Non-Null `caption` comes back `null` -> the Photo collapses.
                        { "__typename": "Photo", "id": "p1", "caption": null },
                        { "__typename": "Video", "id": "v1", "duration": 120 },
                        { "__typename": "Photo", "id": "p2", "caption": "beach" }
                    ]
                }
            })))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.distributed-union.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"{
                  feedNullable {
                    __typename
                    ... on Photo { caption }
                    ... on Video { duration }
                  }
                }"#,
                None,
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        // p1's `null` caption bubbles to the Photo; nullable list element keeps it as `null`.
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "feedNullable": [
              null,
              {
                "__typename": "Video",
                "duration": 120
              },
              {
                "__typename": "Photo",
                "caption": "beach"
              }
            ]
          },
          "errors": [
            {
              "message": "Cannot return null for non-nullable field Photo.caption.",
              "path": [
                "feedNullable",
                0,
                "caption"
              ],
              "extensions": {
                "code": "NON_NULL_VIOLATION"
              }
            }
          ]
        }
        "#);
    }

    #[ntex::test]
    /// A2: a shared aliased response key (`v`) that maps to a DIFFERENT source field per
    /// concrete type (`Book.title` vs `Movie.special`). The fields share a response shape
    /// (both `String!`), which `FieldsInSetCanMerge` requires, but resolve from different
    /// sources; the projection must emit `v` from the right source for each object.
    async fn abstract_aliased_shared_field_per_type() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.nested-abstract.graphql
                  override_subgraph_urls:
                    subgraphs:
                      a:
                        url: "http://{host}/a"
                  "#
            ))
            .build()
            .start()
            .await;

        // The router aliases both source fields to `v` in the subgraph query
        // (`... on Book { v: title } ... on Movie { v: special }`), so the subgraph
        // response is keyed by the alias `v`.
        let _a = server
            .mock("POST", "/a")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"data":{"items":[
                    {"__typename":"Book","v":"GoT"},
                    {"__typename":"Movie","v":"Imax"}
                ]}}"#,
            )
            .create();

        let res = router
            .send_graphql_request(
                r#"{
                  items {
                    __typename
                    ... on Book { v: title }
                    ... on Movie { v: special }
                  }
                }"#,
                None,
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "items": [
              {
                "__typename": "Book",
                "v": "GoT"
              },
              {
                "__typename": "Movie",
                "v": "Imax"
              }
            ]
          }
        }
        "#);
    }

    #[ntex::test]
    /// A4: an interface field (`Item.id`) selected directly on the abstract type, combined with
    /// concrete-only fields in fragments. The directly-selected field applies to every member;
    /// the fragment fields scope to their concrete type.
    async fn abstract_direct_interface_field_with_concrete_fragments() {
        use crate::testkit::mock_subgraphs::mock_subgraphs;
        use serde_json::json;

        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mock_subgraphs(json!({
                "a": {
                    "query": {
                        "items": [
                            { "__typename": "Book", "id": "b1", "title": "GoT" },
                            { "__typename": "Movie", "id": "m1", "runtime": 90 }
                        ]
                    }
                }
            })))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.nested-abstract.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"{
                  items {
                    id
                    ... on Book { title }
                    ... on Movie { runtime }
                  }
                }"#,
                None,
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "items": [
              {
                "id": "b1",
                "title": "GoT"
              },
              {
                "id": "m1",
                "runtime": 90
              }
            ]
          }
        }
        "#);
    }

    #[ntex::test]
    /// A5: a fragment whose type condition matches NONE of the runtime objects. All items are
    /// `Book`, but only a `... on Movie` fragment carries selections — it must contribute
    /// nothing, leaving each `Book` with just its directly-selected fields.
    async fn abstract_fragment_matches_zero_objects() {
        use crate::testkit::mock_subgraphs::mock_subgraphs;
        use serde_json::json;

        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mock_subgraphs(json!({
                "a": {
                    "query": {
                        "items": [
                            { "__typename": "Book", "id": "b1", "title": "A" },
                            { "__typename": "Book", "id": "b2", "title": "B" }
                        ]
                    }
                }
            })))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.nested-abstract.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"{
                  items {
                    __typename
                    id
                    ... on Movie { runtime }
                  }
                }"#,
                None,
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "items": [
              {
                "__typename": "Book",
                "id": "b1"
              },
              {
                "__typename": "Book",
                "id": "b2"
              }
            ]
          }
        }
        "#);
    }

    #[ntex::test]
    /// A6: `@skip`/`@include` under an abstract type. A skipped Non-Null field (`Book.title`,
    /// `String!`) must NOT be treated as a missing required value — it is simply removed, and
    /// the `Book` must survive. An excluded fragment (`... on Movie @include(if: false)`)
    /// contributes nothing.
    async fn abstract_skip_include_no_overbubble() {
        use crate::testkit::mock_subgraphs::mock_subgraphs;
        use serde_json::json;

        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mock_subgraphs(json!({
                "a": {
                    "query": {
                        "items": [
                            { "__typename": "Book", "id": "b1", "title": "GoT" },
                            { "__typename": "Movie", "id": "m1", "runtime": 90 }
                        ]
                    }
                }
            })))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.nested-abstract.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"query($skip: Boolean!, $inc: Boolean!) {
                  items {
                    __typename
                    id
                    ... on Book { title @skip(if: $skip) }
                    ... on Movie @include(if: $inc) { runtime }
                  }
                }"#,
                Some(sonic_rs::json!({ "skip": true, "inc": false })),
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        // `title` is skipped (no bubbling despite `String!`); the `Movie` fragment is excluded.
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "items": [
              {
                "__typename": "Book",
                "id": "b1"
              },
              {
                "__typename": "Movie",
                "id": "m1"
              }
            ]
          }
        }
        "#);
    }

    #[ntex::test]
    /// B1: a Non-Null abstract list element (`feed: [Media!]!`) whose member fully collapses.
    /// Subgraph B returns `null` for `Photo.caption` (`String!`); the `null` bubbles to the
    /// `Photo`, but the element is Non-Null and so is the list, so it bubbles all the way to
    /// `data: null`.
    async fn abstract_nonnull_list_element_collapse_to_data_null() {
        use crate::testkit::mock_subgraphs::mock_subgraphs;
        use serde_json::json;

        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mock_subgraphs(json!({
                "a": {
                    "query": {
                        "feed": [
                            { "__typename": "Photo", "id": "p1" },
                            { "__typename": "Video", "id": "v1" }
                        ]
                    }
                },
                "b": {
                    "entities": [
                        { "__typename": "Photo", "id": "p1", "caption": null },
                        { "__typename": "Video", "id": "v1", "duration": 120 }
                    ]
                }
            })))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.distributed-union.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"{
                  feed {
                    __typename
                    ... on Photo { caption }
                    ... on Video { duration }
                  }
                }"#,
                None,
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": null,
          "errors": [
            {
              "message": "Cannot return null for non-nullable field Photo.caption.",
              "path": [
                "feed",
                0,
                "caption"
              ],
              "extensions": {
                "code": "NON_NULL_VIOLATION"
              }
            }
          ]
        }
        "#);
    }

    #[ntex::test]
    /// B2: a subgraph field error whose `path` runs through an abstract LIST element
    /// (`searchMeta[1].meta.wordCount`). The router must preserve the path — including the
    /// numeric list index and the concrete-type field keys — in the merged response.
    async fn error_path_through_abstract_list_element() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.interface-shared-field.graphql
                  error_masking:
                    all:
                      enabled: false
                  override_subgraph_urls:
                    subgraphs:
                      a:
                        url: "http://{host}/a"
                  "#
            ))
            .build()
            .start()
            .await;

        let _a = server
            .mock("POST", "/a")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"data":{"searchMeta":[
                    {"__typename":"Article","meta":{"wordCount":100}},
                    {"__typename":"Video","meta":{"wordCount":null}}
                ]},"errors":[{"message":"wordCount failed","path":["searchMeta",1,"meta","wordCount"]}]}"#,
            )
            .create();

        let res = router
            .send_graphql_request(
                r#"{
                  searchMeta {
                    __typename
                    meta { wordCount }
                  }
                }"#,
                None,
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "searchMeta": [
              {
                "__typename": "Article",
                "meta": {
                  "wordCount": 100
                }
              },
              {
                "__typename": "Video",
                "meta": {
                  "wordCount": null
                }
              }
            ]
          },
          "errors": [
            {
              "message": "wordCount failed",
              "path": [
                "searchMeta",
                1,
                "meta",
                "wordCount"
              ],
              "extensions": {
                "code": "DOWNSTREAM_SERVICE_ERROR",
                "service": "a"
              }
            }
          ]
        }
        "#);
    }

    #[ntex::test]
    /// B3: partial `data` + `errors` together. One union member's nullable field
    /// (`Order.version`) errors; the `null` stays put (nullable), so `data` keeps the full
    /// shape AND an `errors` entry is present — `data` is NOT collapsed.
    async fn partial_data_with_errors_on_abstract() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.union-shared-field.graphql
                  error_masking:
                    all:
                      enabled: false
                  override_subgraph_urls:
                    subgraphs:
                      a:
                        url: "http://{host}/a"
                  "#
            ))
            .build()
            .start()
            .await;

        let _a = server
            .mock("POST", "/a")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"data":{"payloads":[
                    {"__typename":"ApprovalFlowCreated","order":{"id":"1","version":5}},
                    {"__typename":"ApprovalFlowCompleted","order":{"id":"2","version":null}}
                ]},"errors":[{"message":"version failed","path":["payloads",1,"order","version"]}]}"#,
            )
            .create();

        let res = router
            .send_graphql_request(
                r#"{
                  payloads {
                    __typename
                    ... on ApprovalFlowCreated { order { id version } }
                    ... on ApprovalFlowCompleted { order { id version } }
                  }
                }"#,
                None,
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "payloads": [
              {
                "__typename": "ApprovalFlowCreated",
                "order": {
                  "id": "1",
                  "version": 5
                }
              },
              {
                "__typename": "ApprovalFlowCompleted",
                "order": {
                  "id": "2",
                  "version": null
                }
              }
            ]
          },
          "errors": [
            {
              "message": "version failed",
              "path": [
                "payloads",
                1,
                "order",
                "version"
              ],
              "extensions": {
                "code": "DOWNSTREAM_SERVICE_ERROR",
                "service": "a"
              }
            }
          ]
        }
        "#);
    }

    #[ntex::test]
    /// B4: `@skip`/`@include` removing a Non-Null field at the root. A skipped Non-Null field
    /// is removed from the operation entirely and must NOT be treated as a missing required
    /// value — `data` must keep the rest of the selection.
    async fn skip_nonnull_root_field_no_overbubble() {
        use crate::testkit::mock_subgraphs::mock_subgraphs;
        use serde_json::json;

        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mock_subgraphs(json!({
                "a": {
                    "query": {
                        "items": [
                            { "__typename": "Book", "id": "b1", "title": "GoT" }
                        ]
                    }
                }
            })))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.nested-abstract.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"query($skip: Boolean!) {
                  items {
                    id
                    ... on Book { title @skip(if: $skip) }
                  }
                }"#,
                Some(sonic_rs::json!({ "skip": true })),
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "items": [
              {
                "id": "b1"
              }
            ]
          }
        }
        "#);
    }

    #[ntex::test]
    /// Nested abstract overlap: a field (`detail`) is selected BOTH directly on an
    /// interface (`Thing.detail`) and inside a concrete fragment (`... on Gadget`),
    /// and `detail`'s own type (`Detail`) is abstract. For a `Gadget`, the two
    /// `detail` selections merge, and their child `meta` collides as
    /// `meta(any) { a }` + `meta(RichDetail) { b }`. That overlap must be re-resolved
    /// per concrete `Detail` type, otherwise a `RichDetail` object matches both and
    /// `meta` is projected twice (and `b` leaks). The `Widget` (no `... on Gadget`)
    /// keeps only the interface-level `meta { a }`, even when its `detail` is a
    /// `RichDetail` — proving the `b` selection stays scoped to the `Gadget` branch.
    async fn nested_abstract_overlap_reresolves_merged_children() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.nested-abstract-overlap.graphql
                  override_subgraph_urls:
                    subgraphs:
                      a:
                        url: "http://{host}/a"
                  "#
            ))
            .build()
            .start()
            .await;

        let _a = server
            .mock("POST", "/a")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"data":{"things":[
                    {"__typename":"Gadget","detail":{"__typename":"RichDetail","meta":{"a":"A1","b":"B1"}}},
                    {"__typename":"Gadget","detail":{"__typename":"BasicDetail","meta":{"a":"A2"}}},
                    {"__typename":"Widget","detail":{"__typename":"RichDetail","meta":{"a":"A3","b":"B3"}}}
                ]}}"#,
            )
            .create();

        let res = router
            .send_graphql_request(
                r#"{
                  things {
                    detail { meta { a } }
                    ... on Gadget { detail { ... on RichDetail { meta { b } } } }
                  }
                }"#,
                None,
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        // Gadget+RichDetail: interface `meta { a }` merges with the Gadget/RichDetail
        // `meta { b }` -> `{ a, b }` (one `meta`, not two). Gadget+BasicDetail: only
        // `{ a }`. Widget+RichDetail: only `{ a }` — `b` never leaks past the `Gadget`
        // branch even though the runtime `detail` is a `RichDetail`.
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "things": [
              {
                "detail": {
                  "meta": {
                    "a": "A1",
                    "b": "B1"
                  }
                }
              },
              {
                "detail": {
                  "meta": {
                    "a": "A2"
                  }
                }
              },
              {
                "detail": {
                  "meta": {
                    "a": "A3"
                  }
                }
              }
            ]
          }
        }
        "#);
    }

    #[ntex::test]
    /// https://github.com/graphql-hive/router/issues/1070
    async fn issue_1070_entity_representation_includes_typename() {
        use crate::testkit::{RequestLike, ResponseLike};
        use serde_json::json;

        let subgraphs = TestSubgraphs::builder()
            .with_on_request(|req: RequestLike| {
                let body: serde_json::Value = serde_json::from_slice(req.body.as_ref()?).ok()?;
                let query = body.get("query")?.as_str()?;
                let is_entities = query.contains("_entities");

                let data = match req.path.trim_start_matches('/') {
                    "subgraph-a" if is_entities => {
                        let reps = body.pointer("/variables/representations")?.as_array()?;
                        let entities: Vec<serde_json::Value> = reps
                            .iter()
                            .map(|r| {
                                if r.get("__typename").and_then(|t| t.as_str())
                                    == Some("ProductSearchResultResponse")
                                {
                                    json!({ "__typename": "ProductSearchResultResponse", "bestOffer": { "price": 121 } })
                                } else {
                                    json!(null)
                                }
                            })
                            .collect();
                        json!({ "_entities": entities })
                    }
                    "subgraph-a" => json!({
                        "productSearchResult": {
                            "__typename": "ProductSearchResultResponse",
                            "searchCriteria": { "__typename": "ProductSearchCriteria", "partialCriteria": "partialCriteria" }
                        }
                    }),
                    "subgraph-b" => json!({
                        "_entities": [{ "__typename": "ProductSearchCriteria", "fullCriteria": "full(partialCriteria)" }]
                    }),
                    _ => return None,
                };

                let mut headers = http::HeaderMap::new();
                headers.insert(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/json"),
                );
                Some(ResponseLike::new(
                    axum::http::StatusCode::OK,
                    Some(json!({ "data": data }).to_string()),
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
                    path: src/issues/supergraph.1070.graphql
                  override_subgraph_urls:
                    subgraphs:
                      subgraph-a:
                        url: "{subgraphs_url}/subgraph-a"
                      subgraph-b:
                        url: "{subgraphs_url}/subgraph-b"
                  "#
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"query ReproQuery {
                  productSearchResult(partialCriteria: "partialCriteria") {
                    bestOffer {
                      price
                    }
                  }
                }"#,
                None,
                None,
            )
            .await;

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "productSearchResult": {
              "bestOffer": {
                "price": 121
              }
            }
          }
        }
        "#);
    }

    #[ntex::test]
    /// https://github.com/graphql-hive/router/issues/1164
    ///
    /// Root re-entry that lands on a union (`Viewer = User | Error`).
    /// This test verifies that cross-subgraph root re-entry works correctly, even after making the "jump".
    async fn issue_1164_root_re_entry_into_union() {
        use crate::testkit::mock_subgraphs::mock_subgraphs;
        use serde_json::json;

        async fn run(viewer: serde_json::Value) -> String {
            let subgraphs = TestSubgraphs::builder()
                .with_on_request(mock_subgraphs(json!({
                    "A": {
                        "query": { "viewer": viewer }
                    },
                    "B": {
                        "mutation": { "test": { "query": { "__typename": "Query" } } },
                    }
                })))
                .build()
                .start()
                .await;

            let url = subgraphs.url();

            let router = TestRouter::builder()
                .with_subgraphs(&subgraphs)
                .inline_config(format!(
                    r#"
                         supergraph:
                           source: file
                           path: src/issues/supergraph.1164-with-union.graphql
                         override_subgraph_urls:
                           subgraphs:
                             A:
                               url: "{url}/A"
                             B:
                               url: "{url}/B"
                         "#,
                ))
                .build()
                .start()
                .await;

            let res = router
                .send_graphql_request(
                    r#"
                       mutation {
                         test {
                           query {
                             viewer {
                               ... on User {
                                 id
                                 name
                               }
                               ... on Error {
                                 message
                               }
                             }
                           }
                         }
                       }
                       "#,
                    None,
                    None,
                )
                .await;
            assert!(res.status().is_success(), "Expected 200 OK");
            res.json_body_string_pretty().await
        }

        insta::assert_snapshot!(run(json!({ "__typename": "User", "id": "1", "name": "Jane" })).await, @r#"
           {
             "data": {
               "test": {
                 "query": {
                   "viewer": {
                     "id": "1",
                     "name": "Jane"
                   }
                 }
               }
             }
           }
           "#);

        // `viewer` resolves to an `Error`: `message` from A.
        insta::assert_snapshot!(run(json!({ "__typename": "Error", "message": "boom" })).await, @r#"
           {
             "data": {
               "test": {
                 "query": {
                   "viewer": {
                     "message": "boom"
                   }
                 }
               }
             }
           }
           "#);
    }

    #[ntex::test]
    /// https://github.com/graphql-hive/router/issues/1164
    ///
    /// In this edge-case, we perform a mutation to "PRODUCTS" subgraph, and then do query re-entry for `me` which lives
    /// in another subgraph.
    /// No other fields from "Query/PRODUCTS" are included in the response.
    ///
    /// In this edge-case, we need to ensure to fetch the re-entry field from the current subgraph, even if it's empty, by
    /// including it in the `query { __typename }` explicitly.
    async fn issue_1164_root_re_entry_empty_current_subgraph() {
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

        let res = router
            .send_graphql_request(
                r#"
                mutation {
                  reentryTest { # Nothing from "Query/PRODUCTS" is included in the response
                    query {
                      me {
                        id
                        name
                      }
                    }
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
            "reentryTest": {
              "query": {
                "me": {
                  "id": "1",
                  "name": "Uri Goldshtein"
                }
              }
            }
          }
        }
        "#);
    }

    #[ntex::test]
    /// https://github.com/graphql-hive/router/issues/1455
    /// __typename inside a @provides fieldset must not fail graph construction,
    /// and the router must serve the operation from a single subgraph fetch.
    async fn issue_1455_typename_in_provides_fieldset() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.1455.graphql
                  override_subgraph_urls:
                    subgraphs:
                      owner:
                        url: "http://{host}/owner"
                      provider:
                        url: "http://{host}/provider"
                  "#
            ))
            .build()
            .start()
            .await;

        let provider_mock = server
            .mock("POST", "/provider")
            .expect(1)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"data":{"holder":{"item":{"__typename":"Item","label":"hello"}}}}"#)
            .create();
        // The whole operation is answerable from the @provides view alone,
        // so "owner" must never be called.
        let owner_mock = server.mock("POST", "/owner").expect(0).create();

        let res = router
            .send_graphql_request(
                r#"query { holder { item { __typename label } } }"#,
                None,
                None,
            )
            .await;

        assert!(res.status().is_success(), "Expected 200 OK");
        provider_mock.assert();
        owner_mock.assert();
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "holder": {
              "item": {
                "__typename": "Item",
                "label": "hello"
              }
            }
          }
        }
        "#);
    }

    #[ntex::test]
    /// `usd` needs `price(currency: "USD")` and `eur` needs `price(currency: "EUR")`, both from
    /// `orders`, and the `Order`s come out of an `_entities` fetch. The router asks `orders` for
    /// both prices (under an alias each), and has to send each one to `catalog` for the field
    /// that needs it.
    ///
    /// `catalog` answers with whatever price it gets, so `eur` must be `90`. We used to send
    /// plain `price` - the USD value - for both, and returned `100`.
    async fn requires_with_argument_conflict_after_entity_hop() {
        use crate::testkit::{mock_subgraphs::mock_subgraphs, ResponseLike};
        use serde_json::json;

        let mocks = mock_subgraphs(json!({
            "users": {
                "query": { "user": { "__typename": "User", "id": "u1" } }
            },
            "catalog": {
                // The mock picks the entity that matches the representation, so the price
                // `catalog` receives decides which of these comes back.
                "entities": [
                    { "__typename": "Order", "id": "o1", "price": 100, "usd": 100, "eur": 100 },
                    { "__typename": "Order", "id": "o1", "price": 90, "usd": 90, "eur": 90 }
                ]
            }
        }));
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(move |req| {
                if req.path != "/orders" {
                    return mocks(req);
                }
                // `mock_subgraphs` ignores field arguments, so it can't return a different
                // `price` per currency. Answer the one `orders` fetch by hand, under the keys
                // the query asks each price as.
                let body: serde_json::Value =
                    serde_json::from_slice(req.body.as_deref().unwrap_or_default()).unwrap();
                let query = body["query"].as_str().unwrap_or_default();
                let key = |currency: &str| {
                    let field = format!("price(currency:\"{currency}\")");
                    let at = query.find(&field).expect("price asked for");
                    match query[..at].strip_suffix(':') {
                        Some(head) => head
                            .rsplit(|c: char| !(c.is_alphanumeric() || c == '_'))
                            .next()
                            .unwrap()
                            .to_string(),
                        None => "price".to_string(),
                    }
                };
                let mut order = serde_json::Map::new();
                order.insert("__typename".into(), json!("Order"));
                order.insert("id".into(), json!("o1"));
                order.insert(key("USD"), json!(100));
                order.insert(key("EUR"), json!(90));
                let mut headers = http::HeaderMap::new();
                headers.insert(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/json"),
                );
                Some(ResponseLike::new(
                    axum::http::StatusCode::OK,
                    Some(json!({ "data": { "_entities": [{ "orders": [order] }] } }).to_string()),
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
                    path: src/issues/supergraph.requires-argument-conflict-after-hop.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ user { orders { id usd eur } } }", None, None)
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "user": {
              "orders": [
                {
                  "id": "o1",
                  "usd": 100,
                  "eur": 90
                }
              ]
            }
          }
        }
        "#);

        let catalog_requests = subgraphs
            .get_requests_log("catalog")
            .expect("expected requests to catalog");
        let variables: Vec<serde_json::Value> = catalog_requests
            .iter()
            .map(|req| {
                let body: serde_json::Value =
                    serde_json::from_slice(req.body.as_ref().expect("expected a body")).unwrap();
                body["variables"].clone()
            })
            .collect();
        insta::assert_snapshot!(serde_json::to_string_pretty(&variables).unwrap(), @r#"
        [
          {
            "__batch_reps_0": [
              {
                "__typename": "Order",
                "id": "o1",
                "price": 100
              }
            ],
            "__batch_reps_1": [
              {
                "__typename": "Order",
                "id": "o1",
                "price": 90
              }
            ]
          }
        ]
        "#);
    }

    #[ntex::test]
    /// https://github.com/graphql-hive/router/issues/1829
    ///
    /// `expensiveUsdCategory` needs `category { averagePrice(currency: "USD") }` and
    /// `expensiveEurCategory` needs the EUR one. Planning used to fail, because both calls to `a`
    /// were merged into one with two `averagePrice`s in `category`.
    ///
    /// `a` answers by the price it gets, so `p1`'s `expensiveEurCategory` is only `true` when it
    /// gets the EUR price (30), not the USD one (15).
    async fn issue_1829_nested_requires_with_other_arguments() {
        use crate::testkit::mock_subgraphs::mock_subgraphs;
        use serde_json::json;

        let mocks = mock_subgraphs(json!({
            "b": {
                "query": {
                    "products": [
                        {
                            "__typename": "Product",
                            "upc": "p1",
                            "category": {
                                "averagePrice(currency: \"USD\")": 15,
                                "averagePrice(currency: \"EUR\")": 30
                            }
                        },
                        {
                            "__typename": "Product",
                            "upc": "p2",
                            "category": {
                                "averagePrice(currency: \"USD\")": 8,
                                "averagePrice(currency: \"EUR\")": 16
                            }
                        }
                    ]
                }
            },
            "a": {
                // USD is expensive above 10, EUR above 20
                "entities": [
                    { "__typename": "Product", "upc": "p1", "category": { "averagePrice": 15 }, "expensiveUsdCategory": true, "expensiveEurCategory": false },
                    { "__typename": "Product", "upc": "p1", "category": { "averagePrice": 30 }, "expensiveUsdCategory": true, "expensiveEurCategory": true },
                    { "__typename": "Product", "upc": "p2", "category": { "averagePrice": 8 }, "expensiveUsdCategory": false, "expensiveEurCategory": false },
                    { "__typename": "Product", "upc": "p2", "category": { "averagePrice": 16 }, "expensiveUsdCategory": true, "expensiveEurCategory": false }
                ]
            }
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
                    path: src/issues/supergraph.1829.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"{ products { upc usdAverage: category { averagePrice(currency: "USD") } expensiveUsdCategory expensiveEurCategory } }"#,
                None,
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "products": [
              {
                "upc": "p1",
                "usdAverage": {
                  "averagePrice": 15
                },
                "expensiveUsdCategory": true,
                "expensiveEurCategory": true
              },
              {
                "upc": "p2",
                "usdAverage": {
                  "averagePrice": 8
                },
                "expensiveUsdCategory": false,
                "expensiveEurCategory": false
              }
            ]
          }
        }
        "#);

        let a_requests = subgraphs
            .get_requests_log("a")
            .expect("expected requests to a");
        let variables: Vec<serde_json::Value> = a_requests
            .iter()
            .map(|req| {
                let body: serde_json::Value =
                    serde_json::from_slice(req.body.as_ref().expect("expected a body")).unwrap();
                body["variables"].clone()
            })
            .collect();
        insta::assert_snapshot!(serde_json::to_string_pretty(&variables).unwrap(), @r#"
        [
          {
            "__batch_reps_0": [
              {
                "__typename": "Product",
                "upc": "p1",
                "category": {
                  "averagePrice": 15
                }
              },
              {
                "__typename": "Product",
                "upc": "p2",
                "category": {
                  "averagePrice": 8
                }
              }
            ],
            "__batch_reps_1": [
              {
                "__typename": "Product",
                "upc": "p1",
                "category": {
                  "averagePrice": 30
                }
              },
              {
                "__typename": "Product",
                "upc": "p2",
                "category": {
                  "averagePrice": 16
                }
              }
            ]
          }
        ]
        "#);
    }

    #[ntex::test]
    /// Entities inside lists of lists: `grid: [[Product]]`, `cube: [[[Product]]]`, and
    /// `Product.reviews: [[Review]]` inside `grid`. The products of `cube` used to go to the
    /// subgraph as lists of products, and the reviews in `grid` were never fetched. Both came
    /// back `null` without an error.
    async fn entities_inside_lists_of_lists() {
        use crate::testkit::mock_subgraphs::mock_subgraphs;
        use serde_json::json;

        let product = |id: &str| json!({ "__typename": "Product", "id": id });
        let review = |id: &str| json!({ "__typename": "Review", "id": id });
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mock_subgraphs(json!({
                "catalog": {
                    "query": {
                        "grid": [[product("p1"), null], null, [product("p2")]],
                        "cube": [[[product("p1")], [product("p2"), product("p3")]], [[product("p3")]]],
                        "shelves": [{ "rows": [[product("p1")], [product("p3")]] }, { "rows": null }]
                    }
                },
                "products": {
                    "entities": [
                        { "__typename": "Product", "id": "p1", "name": "Chair",
                          "reviews": [[review("r1"), review("r2")], [review("r3")]] },
                        { "__typename": "Product", "id": "p2", "name": "Desk",
                          "reviews": [[review("r3")]] },
                        { "__typename": "Product", "id": "p3", "name": "Lamp", "reviews": null }
                    ]
                },
                "reviews": {
                    "entities": [
                        { "__typename": "Review", "id": "r1", "body": "Comfy" },
                        { "__typename": "Review", "id": "r2", "body": "Squeaks" },
                        { "__typename": "Review", "id": "r3", "body": "Sturdy" }
                    ]
                }
            })))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: ../bin/router/fixture/tests/nested-entity-lists.supergraph.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                "{ grid { name reviews { body } } cube { name } shelves { rows { name } } }",
                None,
                None,
            )
            .await;
        let body: serde_json::Value =
            serde_json::from_str(&res.json_body_string_pretty().await).unwrap();
        let chair = json!({ "name": "Chair", "reviews": [[{ "body": "Comfy" }, { "body": "Squeaks" }], [{ "body": "Sturdy" }]] });
        let desk = json!({ "name": "Desk", "reviews": [[{ "body": "Sturdy" }]] });
        assert_eq!(
            body,
            json!({
                "data": {
                    "grid": [[chair, null], null, [desk]],
                    "cube": [
                        [[{ "name": "Chair" }], [{ "name": "Desk" }, { "name": "Lamp" }]],
                        [[{ "name": "Lamp" }]]
                    ],
                    "shelves": [{ "rows": [[{ "name": "Chair" }], [{ "name": "Lamp" }]] }, { "rows": null }]
                }
            })
        );
    }

    #[ntex::test]
    /// https://github.com/graphql-hive/router/issues/1309
    ///
    /// `rank` requires the pet's `whiskers` or `tricks`, which only `catalog` has. Both can
    /// come through `Animal`'s key or through their own type's key. They used to go both ways,
    /// so `catalog` got the Cat and the Dog twice, in one batch. Now it gets every pet once, and
    /// not the Bird, nothing is asked of it there.
    ///
    /// The subgraphs are the ones in `bench/subgraphs`, so `ranking` ranks each listing by the
    /// pet it's sent. The Bird is neither a Dog nor a Cat, so its pet is only `__typename`,
    /// and `ranking` still has to get it.
    async fn issue_1309_catalog_gets_every_pet_once() {
        let subgraphs = TestSubgraphs::builder().build().start().await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.1309.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ listings { rank } }", None, None)
            .await;

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "listings": [
              {
                "rank": 12.0
              },
              {
                "rank": 3.0
              },
              {
                "rank": 1.0
              }
            ]
          }
        }
        "#);

        // Every representation each subgraph got, whatever batch variable carries it.
        let called: Vec<String> = ["search", "catalog", "ranking"]
            .into_iter()
            .flat_map(|subgraph| {
                let requests = subgraphs.get_requests_log(subgraph).unwrap_or_default();
                requests.into_iter().map(move |request| {
                    let body: serde_json::Value =
                        serde_json::from_slice(request.body.as_deref().unwrap_or_default())
                            .unwrap_or_default();
                    let variables = body["variables"].as_object().into_iter();
                    let representations: Vec<String> = variables
                        .flat_map(|variables| variables.values())
                        .flat_map(|value| value.as_array().into_iter().flatten())
                        .map(|representation| representation.to_string())
                        .collect();
                    format!("/{subgraph} {}", representations.join(" "))
                })
            })
            .collect();
        insta::assert_snapshot!(called.join("\n"), @r#"
        /search 
        /catalog {"__typename":"Cat","id":"c1"} {"__typename":"Dog","id":"d1"}
        /ranking {"__typename":"Listing","id":"l1","pet":{"__typename":"Cat","whiskers":12}} {"__typename":"Listing","id":"l2","pet":{"__typename":"Dog","tricks":3}} {"__typename":"Listing","id":"l3","pet":{"__typename":"Bird"}}
        "#);
    }

    #[ntex::test]
    /// https://github.com/graphql-hive/router/issues/1311
    ///
    /// The same photo entity appears under both department types. The response must use the
    /// requested width at each response path, including when either branch is conditional.
    async fn issue_1311_each_department_gets_its_own_thumbnail_width() {
        use crate::testkit::mock_subgraphs::mock_subgraphs;
        use serde_json::json;

        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mock_subgraphs(json!({
                "catalog": {
                    "query": { "storefront": { "departments": [
                        { "__typename": "Aquatics", "id": "a1", "photo": { "__typename": "Photo", "id": "p1" } },
                        { "__typename": "Reptiles", "id": "r1", "photo": { "__typename": "Photo", "id": "p1" } },
                        { "__typename": "Aquatics", "id": "a2", "photo": { "__typename": "Photo", "id": "p2" } }
                    ] } }
                },
                "media": {
                    "entities": [
                        { "__typename": "Photo", "id": "p1", "thumbnail(width: 100)": "p1@100", "thumbnail(width: 200)": "p1@200" },
                        { "__typename": "Photo", "id": "p2", "thumbnail(width: 100)": "p2@100", "thumbnail(width: 200)": "p2@200" }
                    ]
                }
            })))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.1311.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let unconditional = r#"{ storefront { departments {
            ... on Aquatics { photo { thumbnail(width: 100) } }
            ... on Reptiles { photo { thumbnail(width: 200) } }
        } } }"#;
        let conditional = r#"query($a: Boolean!, $b: Boolean!) { storefront { departments {
            ... on Aquatics { photo { thumbnail(width: 100) @include(if: $a) } }
            ... on Reptiles { photo { thumbnail(width: 200) @include(if: $b) } }
        } } }"#;

        let mut results = vec![];
        let response = router.send_graphql_request(unconditional, None, None).await;
        results.push(format!("no @include => {}", response.string_body().await));
        for (a, b) in [(true, true), (true, false), (false, true), (false, false)] {
            let variables = sonic_rs::json!({ "a": a, "b": b });
            let response = router
                .send_graphql_request(conditional, Some(variables), None)
                .await;
            results.push(format!("a={a} b={b} => {}", response.string_body().await));
        }

        insta::assert_snapshot!(results.join("\n"), @r#"
        no @include => {"data":{"storefront":{"departments":[{"photo":{"thumbnail":"p1@100"}},{"photo":{"thumbnail":"p1@200"}},{"photo":{"thumbnail":"p2@100"}}]}}}
        a=true b=true => {"data":{"storefront":{"departments":[{"photo":{"thumbnail":"p1@100"}},{"photo":{"thumbnail":"p1@200"}},{"photo":{"thumbnail":"p2@100"}}]}}}
        a=true b=false => {"data":{"storefront":{"departments":[{"photo":{"thumbnail":"p1@100"}},{"photo":{}},{"photo":{"thumbnail":"p2@100"}}]}}}
        a=false b=true => {"data":{"storefront":{"departments":[{"photo":{}},{"photo":{"thumbnail":"p1@200"}},{"photo":{}}]}}}
        a=false b=false => {"data":{"storefront":{"departments":[{"photo":{}},{"photo":{}},{"photo":{}}]}}}
        "#);
    }

    #[ntex::test]
    /// `pricing` resolves `eur` from the EUR price, and the client asks for the GBP one on the
    /// same objects, under `$x`, while Cats get `eur` again under `$y`. Whatever the variables,
    /// every representation `pricing` gets has to carry the EUR price (11 for the cat, 33 for
    /// the dog), never the GBP one (22, 44) or none.
    async fn requires_alias_reaches_pricing_under_every_condition() {
        use crate::testkit::mock_subgraphs::mock_subgraphs;
        use serde_json::json;
        use std::sync::{Arc, Mutex};

        let mocks = mock_subgraphs(json!({
            "shop": {
                "query": { "things": [
                    { "__typename": "Cat", "id": "c1", "price(currency: \"GBP\")": 22, "price(currency: \"EUR\")": 11 },
                    { "__typename": "Dog", "id": "d1", "price(currency: \"GBP\")": 44, "price(currency: \"EUR\")": 33 }
                ] }
            },
            "pricing": {
                "entities": [
                    { "__typename": "Node", "id": "c1", "price": 11, "eur": 1100 },
                    { "__typename": "Node", "id": "d1", "price": 33, "eur": 3300 }
                ]
            }
        }));
        let representations = Arc::new(Mutex::new(Vec::new()));
        let seen_by_mocks = representations.clone();
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(move |request| {
                if request.path == "/pricing" {
                    let body: serde_json::Value =
                        serde_json::from_slice(request.body.as_deref().unwrap_or_default())
                            .unwrap_or_default();
                    // batched calls send `__batch_reps_N`, `[]` when off
                    let lists = body["variables"]
                        .as_object()
                        .into_iter()
                        .flatten()
                        .filter(|(name, _)| {
                            *name == "representations" || name.starts_with("__batch_reps_")
                        })
                        .filter(|(_, list)| list.as_array().is_some_and(|list| !list.is_empty()))
                        .map(|(_, list)| list.to_string());
                    seen_by_mocks.lock().unwrap().extend(lists);
                }
                mocks(request)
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
                    path: src/issues/supergraph.requires-alias-interface-object.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let query = r#"query($x: Boolean!, $y: Boolean!) { things {
            ... on Node @include(if: $x) { price(currency: "GBP") eur }
            ... on Node @include(if: $y) { ... on Cat { eur } }
        } }"#;

        let mut results = vec![];
        for (x, y) in [(true, true), (true, false), (false, true), (false, false)] {
            let variables = sonic_rs::json!({ "x": x, "y": y });
            router
                .send_graphql_request(query, Some(variables), None)
                .await;
            let mut sent = std::mem::take(&mut *representations.lock().unwrap());
            sent.sort();
            results.push(format!("x={x} y={y} => {}", sent.join(" ")));
        }

        insta::assert_snapshot!(results.join("\n"), @r#"
        x=true y=true => [{"__typename":"Node","id":"c1","price":11},{"__typename":"Node","id":"d1","price":33}]
        x=true y=false => [{"__typename":"Node","id":"c1","price":11},{"__typename":"Node","id":"d1","price":33}]
        x=false y=true => [{"__typename":"Node","id":"c1","price":11}]
        x=false y=false =>
        "#);
    }

    #[ntex::test]
    /// `eur` sits under two type conditions (`Node`, then `Cat`), so the `pricing` fetch is
    /// flattened along `things.@|[Node]|[Cat]`. The Cat has to get its `eur` back.
    async fn requires_alias_under_stacked_type_conditions_reaches_the_response() {
        use crate::testkit::mock_subgraphs::mock_subgraphs;
        use serde_json::json;

        let mocks = mock_subgraphs(json!({
            "shop": {
                "query": { "things": [
                    { "__typename": "Cat", "id": "c1", "price(currency: \"EUR\")": 11 },
                    { "__typename": "Dog", "id": "d1", "price(currency: \"EUR\")": 33 }
                ] }
            },
            "pricing": {
                "entities": [
                    { "__typename": "Node", "id": "c1", "price": 11, "eur": 1100 }
                ]
            }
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
                    path: src/issues/supergraph.requires-alias-interface-object.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                r#"query($y: Boolean!) { things { ... on Node @include(if: $y) { ... on Cat { eur } } } }"#,
                Some(sonic_rs::json!({ "y": true })),
                None,
            )
            .await;

        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "things": [
              {
                "eur": 1100
              },
              {}
            ]
          }
        }
        "#);
    }

    #[ntex::test]
    /// `perms` resolves `label` from the admin team, and the client asks for the user team on
    /// the same `me`. `perms` only finds the user when the representation carries the admin
    /// team, so a mixed-up team shows up as `label: null`, and the client's team has to stay
    /// the user one.
    async fn requires_alias_keeps_object_values_apart_under_every_condition() {
        use crate::testkit::mock_subgraphs::mock_subgraphs;
        use serde_json::json;

        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mock_subgraphs(json!({
                "users": {
                    "query": { "me": {
                        "__typename": "User", "id": "u1",
                        "team(role: \"user\")": { "__typename": "Team", "id": "t-user" },
                        "team(role: \"admin\")": { "__typename": "Team", "id": "t-admin" }
                    } },
                    "entities": [
                        {
                            "__typename": "User", "id": "u1",
                            "team(role: \"user\")": { "__typename": "Team", "id": "t-user" },
                            "team(role: \"admin\")": { "__typename": "Team", "id": "t-admin" }
                        }
                    ]
                },
                "teams": {
                    "entities": [
                        { "__typename": "Team", "id": "t-user", "name": "Users" },
                        { "__typename": "Team", "id": "t-admin", "name": "Admins" }
                    ]
                },
                "perms": {
                    "entities": [
                        {
                            "__typename": "User", "id": "u1",
                            "team": { "__typename": "Team", "id": "t-admin", "name": "Admins" },
                            "label": "label of an admin"
                        }
                    ]
                }
            })))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.requires-alias-object-field.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let queries = [
            r#"query($x: Boolean!, $y: Boolean!) { me { team(role: "user") @include(if: $x) { name } label @include(if: $y) } }"#,
            r#"query($x: Boolean!, $y: Boolean!) { me {
                ... on User @include(if: $x) { team(role: "user") { name } label }
                ... on User @include(if: $y) { label }
            } }"#,
        ];

        let mut results = vec![];
        for query in queries {
            for (x, y) in [(true, true), (true, false), (false, true), (false, false)] {
                let variables = sonic_rs::json!({ "x": x, "y": y });
                let response = router
                    .send_graphql_request(query, Some(variables), None)
                    .await;
                results.push(format!("x={x} y={y} => {}", response.string_body().await));
            }
        }

        insta::assert_snapshot!(results.join("\n"), @r#"
        x=true y=true => {"data":{"me":{"team":{"name":"Users"},"label":"label of an admin"}}}
        x=true y=false => {"data":{"me":{"team":{"name":"Users"}}}}
        x=false y=true => {"data":{"me":{"label":"label of an admin"}}}
        x=false y=false => {"data":{"me":{}}}
        x=true y=true => {"data":{"me":{"team":{"name":"Users"},"label":"label of an admin"}}}
        x=true y=false => {"data":{"me":{"team":{"name":"Users"},"label":"label of an admin"}}}
        x=false y=true => {"data":{"me":{"label":"label of an admin"}}}
        x=false y=false => {"data":{"me":{}}}
        "#);
    }

    #[ntex::test]
    /// Mutation fields run in order, including the entity fetches needed to finish a field.
    /// Delaying subgraph `b` verifies that the next root mutation is not sent to `c` early.
    async fn next_mutation_waits_for_entity_fetch_of_previous_one() {
        use crate::testkit::mock_subgraphs::mock_subgraphs;
        use serde_json::json;
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let mocks = mock_subgraphs(json!({
            "a": {
                "mutation": {
                    "addProduct": { "__typename": "Product", "id": "1", "price": 599.99 }
                }
            },
            "b": {
                "entities": [
                    { "__typename": "Product", "id": "1", "price": 599.99, "isExpensive": true }
                ]
            },
            "c": {
                "mutation": { "add": 1 }
            }
        }));
        let answered = Arc::new(Mutex::new(Vec::new()));
        let answered_by_mocks = answered.clone();
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(move |request| {
                answered_by_mocks.lock().unwrap().push(request.path.clone());
                mocks(request)
            })
            .with_path_delay("/b", Duration::from_millis(300))
            .build()
            .start()
            .await;

        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.mutation-order.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let response = router
            .send_graphql_request(
                r#"mutation {
                  create: addProduct(input: { name: "new", price: 599.99 }) { isExpensive }
                  count: add(num: 1)
                }"#,
                None,
                None,
            )
            .await;

        insta::assert_snapshot!(response.string_body().await, @r#"{"data":{"create":{"isExpensive":true},"count":1}}"#);
        assert_eq!(*answered.lock().unwrap(), vec!["/a", "/b", "/c"]);
    }

    #[ntex::test]
    /// A mutation field selected twice under one response key runs once, like GraphQL collects
    /// it into one field. Here one selection is behind `@include` and needs an entity fetch,
    /// the other isn't, and with both on `a` still gets one request.
    async fn mutation_selected_twice_under_one_key_runs_once() {
        use crate::testkit::mock_subgraphs::mock_subgraphs;
        use serde_json::json;
        use std::sync::{Arc, Mutex};

        let mocks = mock_subgraphs(json!({
            "a": {
                "mutation": {
                    "addProduct": { "__typename": "Product", "id": "1", "price": 599.99 }
                }
            },
            "b": {
                "entities": [
                    { "__typename": "Product", "id": "1", "price": 599.99, "isExpensive": true }
                ]
            }
        }));
        let answered = Arc::new(Mutex::new(Vec::new()));
        let answered_by_mocks = answered.clone();
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(move |request| {
                answered_by_mocks.lock().unwrap().push(request.path.clone());
                mocks(request)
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
                    path: src/issues/supergraph.mutation-order.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let response = router
            .send_graphql_request(
                r#"mutation ($run: Boolean!, $withPrice: Boolean!) {
                  ... on Mutation @include(if: $run) {
                    create: addProduct(input: { name: "new", price: 599.99 }) @include(if: $withPrice) { isExpensive }
                    create: addProduct(input: { name: "new", price: 599.99 }) { id }
                  }
                }"#,
                Some(sonic_rs::json!({ "run": true, "withPrice": true })),
                None,
            )
            .await;

        insta::assert_snapshot!(response.string_body().await, @r#"{"data":{"create":{"isExpensive":true,"id":"1"}}}"#);
        assert_eq!(*answered.lock().unwrap(), vec!["/a", "/b"]);
    }

    #[ntex::test]
    /// GraphQL drops a skipped selection before it collects the fields, so a mutation field
    /// selected twice runs at its first selection that's on. With `$b`, `create` runs before
    /// `count`, without it after. Once either way.
    async fn mutation_selected_twice_runs_at_its_first_selection_that_is_on() {
        use crate::testkit::mock_subgraphs::mock_subgraphs;
        use serde_json::json;
        use std::sync::{Arc, Mutex};

        let mocks = mock_subgraphs(json!({
            "a": {
                "mutation": {
                    "addProduct": { "__typename": "Product", "id": "1", "price": 599.99 }
                }
            },
            "b": {
                "entities": [
                    { "__typename": "Product", "id": "1", "price": 599.99, "isExpensive": true }
                ]
            },
            "c": {
                "mutation": { "add": 1 }
            }
        }));
        let answered = Arc::new(Mutex::new(Vec::new()));
        let answered_by_mocks = answered.clone();
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(move |request| {
                answered_by_mocks.lock().unwrap().push(request.path.clone());
                mocks(request)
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
                    path: src/issues/supergraph.mutation-order.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let query = r#"mutation ($b: Boolean!) {
          create: addProduct(input: { name: "new", price: 599.99 }) @include(if: $b) { isExpensive }
          count: add(num: 1)
          create: addProduct(input: { name: "new", price: 599.99 }) { id }
        }"#;

        let response = router
            .send_graphql_request(query, Some(sonic_rs::json!({ "b": true })), None)
            .await;
        insta::assert_snapshot!(response.string_body().await, @r#"{"data":{"create":{"isExpensive":true,"id":"1"},"count":1}}"#);
        assert_eq!(
            std::mem::take(&mut *answered.lock().unwrap()),
            vec!["/a", "/b", "/c"]
        );

        let response = router
            .send_graphql_request(query, Some(sonic_rs::json!({ "b": false })), None)
            .await;
        insta::assert_snapshot!(response.string_body().await, @r#"{"data":{"count":1,"create":{"id":"1"}}}"#);
        assert_eq!(*answered.lock().unwrap(), vec!["/c", "/a"]);
    }

    #[ntex::test]
    /// The selections of `create` are in two root fragments with the same condition, `count`
    /// between them. They can't be merged into the first fragment, or the second `create` would
    /// run before `count` when the first one is off.
    async fn mutation_fragments_with_one_condition_keep_their_order() {
        use crate::testkit::mock_subgraphs::mock_subgraphs;
        use serde_json::json;
        use std::sync::{Arc, Mutex};

        let mocks = mock_subgraphs(json!({
            "a": {
                "mutation": {
                    "addProduct": { "__typename": "Product", "id": "1", "price": 599.99 }
                }
            },
            "b": {
                "entities": [
                    { "__typename": "Product", "id": "1", "price": 599.99, "isExpensive": true }
                ]
            },
            "c": {
                "mutation": { "add": 1 }
            }
        }));
        let answered = Arc::new(Mutex::new(Vec::new()));
        let answered_by_mocks = answered.clone();
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(move |request| {
                answered_by_mocks.lock().unwrap().push(request.path.clone());
                mocks(request)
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
                    path: src/issues/supergraph.mutation-order.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let query = r#"mutation ($outer: Boolean!, $b: Boolean!) {
          ... on Mutation @include(if: $outer) {
            create: addProduct(input: { name: "new", price: 599.99 }) @include(if: $b) { isExpensive }
          }
          count: add(num: 1)
          ... on Mutation @include(if: $outer) {
            create: addProduct(input: { name: "new", price: 599.99 }) { id }
          }
        }"#;

        let response = router
            .send_graphql_request(
                query,
                Some(sonic_rs::json!({ "outer": true, "b": true })),
                None,
            )
            .await;
        insta::assert_snapshot!(response.string_body().await, @r#"{"data":{"create":{"isExpensive":true,"id":"1"},"count":1}}"#);
        assert_eq!(
            std::mem::take(&mut *answered.lock().unwrap()),
            vec!["/a", "/b", "/c"]
        );

        let response = router
            .send_graphql_request(
                query,
                Some(sonic_rs::json!({ "outer": true, "b": false })),
                None,
            )
            .await;
        insta::assert_snapshot!(response.string_body().await, @r#"{"data":{"count":1,"create":{"id":"1"}}}"#);
        assert_eq!(
            std::mem::take(&mut *answered.lock().unwrap()),
            vec!["/c", "/a"]
        );

        // the same inside another conditional fragment, which is still the root
        let nested = r#"mutation ($wrap: Boolean!, $outer: Boolean!, $b: Boolean!) {
          ... on Mutation @include(if: $wrap) {
            ... on Mutation @include(if: $outer) {
              create: addProduct(input: { name: "new", price: 599.99 }) @include(if: $b) { isExpensive }
            }
            count: add(num: 1)
            ... on Mutation @include(if: $outer) {
              create: addProduct(input: { name: "new", price: 599.99 }) { id }
            }
          }
        }"#;
        for (b, expected) in [(true, vec!["/a", "/b", "/c"]), (false, vec!["/c", "/a"])] {
            let response = router
                .send_graphql_request(
                    nested,
                    Some(sonic_rs::json!({ "wrap": true, "outer": true, "b": b })),
                    None,
                )
                .await;
            assert!(response.string_body().await.contains(r#""count":1"#));
            assert_eq!(
                std::mem::take(&mut *answered.lock().unwrap()),
                expected,
                "b: {b}"
            );
        }
    }

    #[ntex::test]
    /// A mutation whose only selection `@include(if: $b) @skip(if: $b)` never lets run has
    /// nothing to do, like one whose every field is skipped.
    async fn mutation_selection_that_never_runs_sends_nothing() {
        use std::sync::{Arc, Mutex};

        let answered = Arc::new(Mutex::new(Vec::new()));
        let answered_by_mocks = answered.clone();
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(move |request| {
                answered_by_mocks.lock().unwrap().push(request.path.clone());
                None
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
                    path: src/issues/supergraph.mutation-order.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let response = router
            .send_graphql_request(
                r#"mutation ($b: Boolean!) {
                  create: addProduct(input: { name: "new", price: 599.99 }) @include(if: $b) @skip(if: $b) { id }
                }"#,
                Some(sonic_rs::json!({ "b": true })),
                None,
            )
            .await;
        insta::assert_snapshot!(response.string_body().await, @r#"{"data":{}}"#);
        assert!(answered.lock().unwrap().is_empty());
    }

    #[ntex::test]
    /// https://github.com/graphql-hive/router/issues/1189
    ///
    /// When every field of a query or a mutation is skipped, there's nothing to plan, and the
    /// data is `{}`. A static `@skip(if: true)` or `@include(if: false)` removes the fields
    /// before planning, which used to fail with `QUERY_PLAN_BUILD_FAILED`.
    async fn issue_1189_operation_with_every_field_skipped() {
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

        let cases = [
            ("{ topProducts @skip(if: true) { name } }", None),
            ("{ topProducts @include(if: false) { name } }", None),
            (
                "{ ... on Query @skip(if: true) { topProducts { name } } }",
                None,
            ),
            ("mutation { __typename @skip(if: true) }", None),
            (
                "query ($v: Boolean!) { topProducts @skip(if: $v) { name } }",
                Some(sonic_rs::json!({ "v": true })),
            ),
        ];
        let mut responses = vec![];
        for (query, variables) in cases {
            let res = router.send_graphql_request(query, variables, None).await;
            let status = res.status();
            responses.push(format!("{query}\n{status} {}", res.string_body().await));
        }

        insta::assert_snapshot!(responses.join("\n\n"), @r#"
        { topProducts @skip(if: true) { name } }
        200 OK {"data":{}}

        { topProducts @include(if: false) { name } }
        200 OK {"data":{}}

        { ... on Query @skip(if: true) { topProducts { name } } }
        200 OK {"data":{}}

        mutation { __typename @skip(if: true) }
        200 OK {"data":{}}

        query ($v: Boolean!) { topProducts @skip(if: $v) { name } }
        200 OK {"data":{}}
        "#);
    }

    #[ntex::test]
    /// Found by the differential test, case 824.
    ///
    /// `notes` and `price` are in `... on Product @include(if: $a)`, so `products` is only called
    /// for them when `$a` is true, and only then does `reviews` send the product's `__typename`.
    /// `price` has its own condition too, so it gets its own call. Batching the two calls into
    /// one dropped `$a`, so with `$a: false` the router still called `products`, with
    /// `{"upc":"1"}` and no `__typename`. `products` rejected the whole request, so `me`'s
    /// product `name`, sent in the same request, was null.
    async fn batched_calls_keep_their_fragment_condition() {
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

        let res = router
            .send_graphql_request(
                r#"query ($a: Boolean!, $b: Boolean!) {
                  me { reviews { product { name } } }
                  user(id: "1") {
                    reviews {
                      product {
                        upc
                        ... on Product @include(if: $a) {
                          notes
                          price @include(if: $b)
                        }
                      }
                    }
                  }
                }"#,
                Some(sonic_rs::json!({ "a": false, "b": true })),
                None,
            )
            .await;
        let response = res.string_body().await;

        // Every representation `products` got, whatever batch variable carries it.
        let representations: Vec<String> = subgraphs
            .get_requests_log("products")
            .unwrap_or_default()
            .into_iter()
            .flat_map(|request| {
                let body: serde_json::Value =
                    serde_json::from_slice(request.body.as_deref().unwrap_or_default())
                        .unwrap_or_default();
                let variables = body["variables"].as_object().cloned().unwrap_or_default();
                variables
                    .into_iter()
                    .flat_map(|(_, value)| value.as_array().cloned().unwrap_or_default())
                    .map(|representation| representation.to_string())
                    .collect::<Vec<_>>()
            })
            .collect();

        insta::assert_snapshot!(format!("{response}\n/products {}", representations.join(" ")), @r#"
        {"data":{"me":{"reviews":[{"product":{"name":"Table"}},{"product":{"name":"Table"}}]},"user":{"reviews":[{"product":{"upc":"1"}},{"product":{"upc":"1"}}]}}}
        /products {"__typename":"Product","upc":"1"}
        "#);
    }

    #[ntex::test]
    /// https://github.com/graphql-hive/router/issues/1669
    ///
    /// `searchBox` requires `petCount` from `favorites`, on a page keyed by `__typename` alone.
    /// `favorites` returns `null` for the page, so `petCount` is missing. `petsearch` can still
    /// resolve the page, since its key is only `__typename`, so it has to get the page with
    /// `petCount: null`. The router used to leave the page out, so `searchBox` was missing, and
    /// being non-null, it nulled the whole page without an error.
    async fn issue_1669_requires_from_null_entity_keyed_by_typename() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.1669.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                "{ favoritesPage { searchBox { placeholder } } }",
                None,
                None,
            )
            .await;
        let response = res.string_body().await;

        // Every representation `petsearch` got.
        let representations: Vec<String> = subgraphs
            .get_requests_log("petsearch")
            .unwrap_or_default()
            .into_iter()
            .flat_map(|request| {
                let body: serde_json::Value =
                    serde_json::from_slice(request.body.as_deref().unwrap_or_default())
                        .unwrap_or_default();
                let variables = body["variables"].as_object().cloned().unwrap_or_default();
                variables
                    .into_iter()
                    .flat_map(|(_, value)| value.as_array().cloned().unwrap_or_default())
                    .map(|representation| representation.to_string())
                    .collect::<Vec<_>>()
            })
            .collect();

        insta::assert_snapshot!(format!("{response}\n/petsearch {}", representations.join(" ")), @r#"
        {"data":{"favoritesPage":{"searchBox":{"placeholder":"Find a pet"}}}}
        /petsearch {"__typename":"FavoritesPage","petCount":null}
        "#);
    }

    #[ntex::test]
    /// From the differential test, with the `@requires` fix. `$a` is false, so the second
    /// `reviews` is left out and the product at `me.reviews.@.product` has only the `__typename`
    /// of the first one, no `upc`. The `inventory` call for `shippingEstimate` still runs there,
    /// as the planner gives it `$b` but not `$a`, so it finds a product without its key. The
    /// router sent it anyway, as `{"__typename":"Product","price":null,"weight":null}`, and
    /// `inventory` answered "Entity not found". A product without its key stays out.
    async fn entity_without_its_key_is_not_sent_with_its_requires_fields() {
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

        let res = router
            .send_graphql_request(
                r#"query ($a: Boolean!, $b: Boolean!) {
                  me {
                    reviews { product { __typename } }
                    reviews @include(if: $a) { product @include(if: $b) { shippingEstimate } }
                  }
                }"#,
                Some(sonic_rs::json!({ "a": false, "b": true })),
                None,
            )
            .await;
        let response = res.string_body().await;

        // Every representation `inventory` got.
        let representations: Vec<String> = subgraphs
            .get_requests_log("inventory")
            .unwrap_or_default()
            .into_iter()
            .flat_map(|request| {
                let body: serde_json::Value =
                    serde_json::from_slice(request.body.as_deref().unwrap_or_default())
                        .unwrap_or_default();
                let variables = body["variables"].as_object().cloned().unwrap_or_default();
                variables
                    .into_iter()
                    .flat_map(|(_, value)| value.as_array().cloned().unwrap_or_default())
                    .map(|representation| representation.to_string())
                    .collect::<Vec<_>>()
            })
            .collect();
        let inventory = if representations.is_empty() {
            "not called".to_string()
        } else {
            representations.join(" ")
        };

        insta::assert_snapshot!(format!("{response}\n/inventory {inventory}"), @r#"
        {"data":{"me":{"reviews":[{"product":{"__typename":"Product"}},{"product":{"__typename":"Product"}}]}}}
        /inventory not called
        "#);
    }

    #[ntex::test]
    /// Composition accepts `@requiresScopes(scopes: [[]])` and `@requiresScopes(scopes: [])`
    /// and keeps them in the supergraph
    async fn requires_scopes_with_empty_groups_requires_nothing() {
        let subgraphs = TestSubgraphs::builder().build().start().await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.requires-scopes-empty-group.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ me { id name } }", None, None)
            .await;
        insta::assert_snapshot!(res.string_body().await, @r#"{"data":{"me":{"id":"1","name":"Uri Goldshtein"}}}"#);

        let res = router
            .send_graphql_request("{ me { birthday username } }", None, None)
            .await;
        insta::assert_snapshot!(res.string_body().await, @r#"{"data":{"me":{"birthday":1234567890,"username":"urigo"}}}"#);
    }

    #[ntex::test]
    /// `reviewsOfSimilar` `@requires(fields: "similar { id }")`, and `similar` is `[Book]`. The
    /// `null`s in it have to reach `reviews` too, it may count them or read their positions.
    async fn requires_keeps_null_list_items() {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mock_subgraphs(json!({
                "books": {
                    "query": { "books": [{ "__typename": "Book", "id": "1" }] }
                },
                "products": {
                    "entities": [{
                        "__typename": "Book",
                        "id": "1",
                        "similar": [
                            null,
                            { "__typename": "Book", "id": "2" },
                            null,
                            { "__typename": "Book", "id": "3" }
                        ]
                    }]
                },
                "reviews": {
                    "entities": [{
                        "__typename": "Book",
                        "id": "1",
                        "similar": [
                            null,
                            { "__typename": "Book", "id": "2" },
                            null,
                            { "__typename": "Book", "id": "3" }
                        ],
                        "reviewsOfSimilar": [{ "__typename": "Review", "id": 7 }]
                    }]
                }
            })))
            .build()
            .start()
            .await;
        let url = subgraphs.url();
        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: ../bin/router/fixture/tests/abstract-types.supergraph.graphql
                  override_subgraph_urls:
                    subgraphs:
                      books:
                        url: "{url}/books"
                      products:
                        url: "{url}/products"
                      reviews:
                        url: "{url}/reviews"
                  "#
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ books { reviewsOfSimilar { id } } }", None, None)
            .await;
        insta::assert_snapshot!(
            res.string_body().await,
            @r#"{"data":{"books":[{"reviewsOfSimilar":[{"id":7}]}]}}"#
        );

        let requests = subgraphs.get_requests_log("reviews").unwrap();
        let body: serde_json::Value =
            serde_json::from_slice(requests[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(
            body["variables"]["representations"][0]["similar"],
            json!([null, { "id": "2" }, null, { "id": "3" }])
        );
    }

    /// `nested-field-key` resolves `Item` by `group { tag }`, `source` by `group { id }`. The
    /// call for `valueNestedField` has to send `group { tag }`, the mock finds nothing with
    /// `group { id }`, like a real subgraph wouldn't.
    #[ntex::test]
    async fn requires_sends_the_key_of_its_own_subgraph() {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mock_subgraphs(json!({
                "source": {
                    "query": {
                        "list": {
                            "items": [{
                                "__typename": "Item",
                                "group": { "id": "g1", "tag": "t1" },
                                "tag": { "id": "tag1" }
                            }]
                        }
                    }
                },
                "nested-field-key": {
                    "entities": [{
                        "__typename": "Item",
                        "group": { "tag": "t1" },
                        "tag": { "id": "tag1" },
                        "valueNestedField": "v1"
                    }]
                }
            })))
            .build()
            .start()
            .await;
        let url = subgraphs.url();
        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: ../bin/router/fixture/issues/requires-circular-keys.supergraph.graphql
                  override_subgraph_urls:
                    subgraphs:
                      source:
                        url: "{url}/source"
                      nested-field-key:
                        url: "{url}/nested-field-key"
                      value:
                        url: "{url}/value"
                      direct-key:
                        url: "{url}/direct-key"
                      object-fragment-key:
                        url: "{url}/object-fragment-key"
                      interface-fragment-key:
                        url: "{url}/interface-fragment-key"
                      interface-key:
                        url: "{url}/interface-key"
                  "#
            ))
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ list { items { valueNestedField } } }", None, None)
            .await;
        insta::assert_snapshot!(
            res.string_body().await,
            @r#"{"data":{"list":{"items":[{"valueNestedField":"v1"}]}}}"#
        );

        let requests = subgraphs.get_requests_log("nested-field-key").unwrap();
        let body: serde_json::Value =
            serde_json::from_slice(requests.last().unwrap().body.as_deref().unwrap()).unwrap();
        assert_eq!(
            body["variables"]["representations"][0]["group"],
            json!({ "tag": "t1" })
        );
    }

    /// `{ t { x: id  id: x  y } }`. The key `id` that `c` needs comes from `b` as
    /// `_internal_qp_alias_0`, and the client's `id: x` is another field under the same name. The
    /// router used to check the key by looking at `id`, the client's field, so when that came from
    /// `a` and `a` was slower than `b`, `id` wasn't there yet, `t` wasn't sent to `c`, and `y` came
    /// back `null`. `c` resolves `x` too, so the plan now asks `c` for it along with `y`, but the
    /// key still has to be read from `_internal_qp_alias_0`, whichever subgraph answers first.
    ///
    /// With `{ t { x: id  id: y } }`, the client's `id` is `c`'s `y`, so it can't exist before
    /// `c` is called. The router still has to send `c` the key it got from `b`.
    #[ntex::test]
    async fn aliased_key_does_not_depend_on_the_fetch_with_the_clients_field() {
        use std::time::Duration;

        for slow in ["/a", "/b"] {
            let subgraphs = TestSubgraphs::builder()
                .with_on_request(mock_subgraphs(json!({
                    "a": { "query": { "t": { "x": 7 } } },
                    "b": { "query": { "t": { "__typename": "T", "id": "1" } } },
                    "c": { "entities": [{ "__typename": "T", "id": "1", "x": 7, "y": 41 }] }
                })))
                .with_path_delay(slow, Duration::from_millis(200))
                .build()
                .start()
                .await;
            let router = TestRouter::builder()
                .with_subgraphs(&subgraphs)
                .inline_config(
                    r#"
                      supergraph:
                        source: file
                        path: src/issues/supergraph.aliased-key-collision.graphql
                      "#,
                )
                .build()
                .start()
                .await;

            let res = router
                .send_graphql_request("{ t { x: id id: x y } }", None, None)
                .await;
            assert_eq!(
                res.string_body().await,
                r#"{"data":{"t":{"x":"1","id":7,"y":41}}}"#,
                "with {slow} slow"
            );

            // The client's `id` is `c`'s `y`, so it can't be there before `c` is called. `c` still
            // gets the key from `b`.
            let res = router
                .send_graphql_request("{ t { x: id id: y } }", None, None)
                .await;
            assert_eq!(
                res.string_body().await,
                r#"{"data":{"t":{"x":"1","id":41}}}"#,
                "with {slow} slow"
            );
        }
    }

    /// `__typename` of the root type needs no subgraph: the router knows it's `Query`. Alone it
    /// sends nothing, next to other fields it isn't asked of the subgraph.
    #[ntex::test]
    async fn root_typename_is_answered_without_a_subgraph() {
        let subgraphs = TestSubgraphs::builder()
            .with_on_request(mock_subgraphs(json!({
                "a": { "query": { "t": { "x": 7 } } },
                "b": { "query": { "t": { "__typename": "T", "id": "1" } } },
                "c": { "entities": [{ "__typename": "T", "id": "1", "x": 7, "y": 41 }] }
            })))
            .build()
            .start()
            .await;
        let router = TestRouter::builder()
            .with_subgraphs(&subgraphs)
            .inline_config(
                r#"
                  supergraph:
                    source: file
                    path: src/issues/supergraph.aliased-key-collision.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request("{ __typename alias: __typename }", None, None)
            .await;
        assert_eq!(
            res.string_body().await,
            r#"{"data":{"__typename":"Query","alias":"Query"}}"#
        );
        for subgraph in ["a", "b", "c"] {
            assert!(
                subgraphs
                    .get_requests_log(subgraph)
                    .is_none_or(|requests| requests.is_empty()),
                "{subgraph} was called"
            );
        }

        let res = router
            .send_graphql_request("{ __typename t { x } }", None, None)
            .await;
        assert_eq!(
            res.string_body().await,
            r#"{"data":{"__typename":"Query","t":{"x":7}}}"#
        );
        let requests = subgraphs.get_requests_log("a").expect("a was called");
        let body: serde_json::Value =
            serde_json::from_slice(requests.last().unwrap().body.as_deref().unwrap()).unwrap();
        assert_eq!(body["query"], json!("{t{x}}"));
    }

    #[ntex::test]
    /// A provided field the subgraph's type doesn't list, selected twice on one type: both
    /// selections are one field in the subgraph's response, so with `$show` the client gets both
    /// children in one object. Next to `Book.details` (same type) the two `Movie.details` stay
    /// one field, without an alias.
    async fn provided_field_missing_from_the_subgraph_keeps_its_selections_together() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: ../bin/router/fixture/tests/provides-missing-external-entry.supergraph.graphql
                  override_subgraph_urls:
                    subgraphs:
                      shelf:
                        url: "http://{host}/shelf"
                  "#
            ))
            .build()
            .start()
            .await;

        // what shelf answers, matched by the shape of the query it gets
        let _same_key = server
            .mock("POST", "/shelf")
            .match_body(mockito::Matcher::Regex(
                r"on Movie\{details\{x\} details @include".to_string(),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"data":{"media":[{"__typename":"Movie","details":{"x":"mx","y":"my"}}]}}"#,
            )
            .create();
        let _shared_alias = server
            .mock("POST", "/shelf")
            .match_body(mockito::Matcher::Regex(
                r"on Book\{details\{[^}]*\}\} \.\.\.on Movie\{details\{[^}]*\} details @include"
                    .to_string(),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"data":{"media":[
                    {"__typename":"Book","details":{"x":"bx"}},
                    {"__typename":"Movie","details":{"x":"mx","y":"my"}}
                ]}}"#,
            )
            .create();

        let res = router
            .send_graphql_request(
                r#"query ($show: Boolean!) {
                  media { ... on Movie { details { x } details @include(if: $show) { y } } }
                }"#,
                Some(sonic_rs::json!({ "show": true })),
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "media": [
              {
                "details": {
                  "x": "mx",
                  "y": "my"
                }
              }
            ]
          }
        }
        "#);

        let res = router
            .send_graphql_request(
                r#"query ($show: Boolean!) {
                  media {
                    ... on Book { details { x } }
                    ... on Movie { details { x } details @include(if: $show) { y } }
                  }
                }"#,
                Some(sonic_rs::json!({ "show": true })),
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "media": [
              {
                "details": {
                  "x": "bx"
                }
              },
              {
                "details": {
                  "x": "mx",
                  "y": "my"
                }
              }
            ]
          }
        }
        "#);
    }

    #[ntex::test]
    /// A provided field the subgraph's type doesn't list, next to `Book.extras` of the same type,
    /// and `Film.x` under it, which gets an alias as `Print.x` has another type in the subgraph.
    /// The client gets both keys back.
    async fn provided_field_missing_from_the_subgraph_and_a_field_under_it_get_aliases() {
        let mut server = mockito::Server::new_async().await;
        let host = server.host_with_port();

        let router = TestRouter::builder()
            .inline_config(format!(
                r#"
                  supergraph:
                    source: file
                    path: ../bin/router/fixture/tests/provides-missing-external-entry.supergraph.graphql
                  override_subgraph_urls:
                    subgraphs:
                      shelf:
                        url: "http://{host}/shelf"
                  "#
            ))
            .build()
            .start()
            .await;

        // what shelf answers, matched by the shape of the query it gets
        let _shelf = server
            .mock("POST", "/shelf")
            .match_body(mockito::Matcher::Regex(
                r"on Movie\{extras\{\.\.\.on Print\{[^}]*\} \.\.\.on Film\{x__Film:x\}".to_string(),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"data":{"media":[
                    {"__typename":"Book","extras":{"__typename":"Print","x":"bp"}},
                    {"__typename":"Movie","extras":{"__typename":"Film","x__Film":"mf"}},
                    {"__typename":"Movie","extras":{"__typename":"Print","x":"mp"}}
                ]}}"#,
            )
            .create();

        let res = router
            .send_graphql_request(
                r#"{
                  media {
                    ... on Book { extras { ... on Print { x } } }
                    ... on Movie { extras { ... on Print { x } ... on Film { x } } }
                  }
                }"#,
                None,
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "media": [
              {
                "extras": {
                  "x": "bp"
                }
              },
              {
                "extras": {
                  "x": "mf"
                }
              },
              {
                "extras": {
                  "x": "mp"
                }
              }
            ]
          }
        }
        "#);
    }

    #[ntex::test]
    /// `a` has `owner: Owner!` on `Dog` and `owner: Owner` on `Pet`, so `Dog`'s is asked for as
    /// `owner__Dog`. Both are the same `owner` of the same dog: what they bring is merged,
    /// whichever comes first. The plain `owner` used to replace what `owner__Dog` had brought,
    /// and `name` came back `null`.
    async fn field_aliased_per_type_before_the_plain_one() {
        use crate::testkit::ResponseLike;

        let subgraphs = TestSubgraphs::builder()
            .with_on_request(|req| {
                let body: serde_json::Value =
                    serde_json::from_slice(req.body.as_deref().unwrap_or_default()).unwrap();
                assert_eq!(
                    body["query"],
                    "{pet{...on Dog{owner__Dog:owner{name}} owner{id} __typename}}"
                );
                let mut headers = http::HeaderMap::new();
                headers.insert(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/json"),
                );
                let pet = r#"{"owner__Dog":{"name":"Ann"},"owner":{"id":"1"},"__typename":"Dog"}"#;
                Some(ResponseLike::new(
                    axum::http::StatusCode::OK,
                    Some(format!(r#"{{"data":{{"pet":{pet}}}}}"#)),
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
                    path: src/issues/supergraph.type-alias-before-its-field.graphql
                  "#,
            )
            .build()
            .start()
            .await;

        let res = router
            .send_graphql_request(
                "{ pet { ... on Dog { owner { name } } owner { id } } }",
                None,
                None,
            )
            .await;
        assert!(res.status().is_success(), "Expected 200 OK");
        insta::assert_snapshot!(res.json_body_string_pretty().await, @r#"
        {
          "data": {
            "pet": {
              "owner": {
                "name": "Ann",
                "id": "1"
              }
            }
          }
        }
        "#);
    }
}
