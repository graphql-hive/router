use crate::query_planner::{
    tests::testkit::{build_query_plan_with_defaults, init_logger},
    utils::parsing::parse_operation,
};
use std::error::Error;

#[test]
fn two_same_service_calls_with_args_conflicts() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          products {
            isExpensive # price(withDiscount: false)
            reducedPrice # price(withDiscount: true)
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/two-same-service-calls.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "inventory") {
          {
            products {
              __typename
              upc
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "products") {
            {
              ... on Product {
                __typename
                upc
              }
            } =>
            {
              ... on Product {
                price(withDiscount: true)
                _internal_qp_alias_0: price(withDiscount: false)
              }
            }
          },
        },
        BatchFetch(service: "inventory") {
          {
            _e0 {
              paths: [
                "products.@"
              ]
              {
                ... on Product {
                  __typename
                  price: _internal_qp_alias_0
                  upc
                }
              }
            }
            _e1 {
              paths: [
                "products.@"
              ]
              {
                ... on Product {
                  __typename
                  price
                  upc
                }
              }
            }
          }
          {
            _e0: _entities(representations: $__batch_reps_0) {
              ... on Product {
                reducedPrice
              }
            }
            _e1: _entities(representations: $__batch_reps_1) {
              ... on Product {
                isExpensive
              }
            }
          }
        },
      },
    },
    "#);
    insta::assert_snapshot!(format!("{}", sonic_rs::to_string_pretty(&query_plan).unwrap_or_default()), @r#"
    {
      "kind": "QueryPlan",
      "node": {
        "kind": "Sequence",
        "nodes": [
          {
            "kind": "Fetch",
            "serviceName": "inventory",
            "operationKind": "query",
            "operation": "{products{__typename upc}}"
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "products"
              },
              "@"
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "products",
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!){_entities(representations: $representations){...on Product{price(withDiscount: true) _internal_qp_alias_0: price(withDiscount: false)}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "Product",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "upc"
                    }
                  ]
                }
              ]
            }
          },
          {
            "kind": "BatchFetch",
            "serviceName": "inventory",
            "operationKind": "query",
            "operation": "query($__batch_reps_0:[_Any!]!, $__batch_reps_1:[_Any!]!){_e0: _entities(representations: $__batch_reps_0){...on Product{reducedPrice}} _e1: _entities(representations: $__batch_reps_1){...on Product{isExpensive}}}",
            "entityBatch": {
              "aliases": [
                {
                  "alias": "_e0",
                  "representationsVariableName": "__batch_reps_0",
                  "paths": [
                    [
                      {
                        "Field": "products"
                      },
                      "@"
                    ]
                  ],
                  "requires": [
                    {
                      "kind": "InlineFragment",
                      "typeCondition": "Product",
                      "selections": [
                        {
                          "kind": "Field",
                          "name": "__typename"
                        },
                        {
                          "kind": "Field",
                          "name": "_internal_qp_alias_0",
                          "alias": "price"
                        },
                        {
                          "kind": "Field",
                          "name": "upc"
                        }
                      ]
                    }
                  ]
                },
                {
                  "alias": "_e1",
                  "representationsVariableName": "__batch_reps_1",
                  "paths": [
                    [
                      {
                        "Field": "products"
                      },
                      "@"
                    ]
                  ],
                  "requires": [
                    {
                      "kind": "InlineFragment",
                      "typeCondition": "Product",
                      "selections": [
                        {
                          "kind": "Field",
                          "name": "__typename"
                        },
                        {
                          "kind": "Field",
                          "name": "price"
                        },
                        {
                          "kind": "Field",
                          "name": "upc"
                        }
                      ]
                    }
                  ]
                }
              ]
            }
          }
        ]
      }
    }
    "#);
    Ok(())
}

#[test]
fn two_same_service_calls() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          products {
            isExpensive
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/two-same-service-calls.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "inventory") {
          {
            products {
              __typename
              upc
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "products") {
            {
              ... on Product {
                __typename
                upc
              }
            } =>
            {
              ... on Product {
                price(withDiscount: true)
              }
            }
          },
        },
        Flatten(path: "products.@") {
          Fetch(service: "inventory") {
            {
              ... on Product {
                __typename
                price
                upc
              }
            } =>
            {
              ... on Product {
                isExpensive
              }
            }
          },
        },
      },
    },
    "#);
    insta::assert_snapshot!(format!("{}", sonic_rs::to_string_pretty(&query_plan).unwrap_or_default()), @r#"
    {
      "kind": "QueryPlan",
      "node": {
        "kind": "Sequence",
        "nodes": [
          {
            "kind": "Fetch",
            "serviceName": "inventory",
            "operationKind": "query",
            "operation": "{products{__typename upc}}"
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "products"
              },
              "@"
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "products",
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!){_entities(representations: $representations){...on Product{price(withDiscount: true)}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "Product",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "upc"
                    }
                  ]
                }
              ]
            }
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "products"
              },
              "@"
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "inventory",
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!){_entities(representations: $representations){...on Product{isExpensive}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "Product",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "price"
                    },
                    {
                      "kind": "Field",
                      "name": "upc"
                    }
                  ]
                }
              ]
            }
          }
        ]
      }
    }
    "#);
    Ok(())
}

#[test]
fn simplest_requires() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          products {
            isExpensive
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simplest-requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products") {
          {
            products {
              __typename
              upc
              price
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "inventory") {
            {
              ... on Product {
                __typename
                price
                upc
              }
            } =>
            {
              ... on Product {
                isExpensive
              }
            }
          },
        },
      },
    },
    "#);
    insta::assert_snapshot!(format!("{}", sonic_rs::to_string_pretty(&query_plan).unwrap_or_default()), @r#"
    {
      "kind": "QueryPlan",
      "node": {
        "kind": "Sequence",
        "nodes": [
          {
            "kind": "Fetch",
            "serviceName": "products",
            "operationKind": "query",
            "operation": "{products{__typename upc price}}"
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "products"
              },
              "@"
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "inventory",
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!){_entities(representations: $representations){...on Product{isExpensive}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "Product",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "price"
                    },
                    {
                      "kind": "Field",
                      "name": "upc"
                    }
                  ]
                }
              ]
            }
          }
        ]
      }
    }
    "#);
    Ok(())
}

#[test]
fn simplest_requires_with_local_sibling() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          products {
            isExpensive
            isAvailable
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-local-sibling.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products") {
          {
            products {
              __typename
              upc
              price
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "inventory") {
            {
              ... on Product {
                __typename
                price
                upc
              }
            } =>
            {
              ... on Product {
                isExpensive
                isAvailable
              }
            }
          },
        },
      },
    },
    "#);
    insta::assert_snapshot!(format!("{}", sonic_rs::to_string_pretty(&query_plan).unwrap_or_default()), @r#"
    {
      "kind": "QueryPlan",
      "node": {
        "kind": "Sequence",
        "nodes": [
          {
            "kind": "Fetch",
            "serviceName": "products",
            "operationKind": "query",
            "operation": "{products{__typename upc price}}"
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "products"
              },
              "@"
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "inventory",
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!){_entities(representations: $representations){...on Product{isExpensive isAvailable}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "Product",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "price"
                    },
                    {
                      "kind": "Field",
                      "name": "upc"
                    }
                  ]
                }
              ]
            }
          }
        ]
      }
    }
    "#);
    Ok(())
}

#[test]
fn simple_requires() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          products {
            shippingEstimate
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products") {
          {
            products {
              __typename
              upc
              price
              weight
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "inventory") {
            {
              ... on Product {
                __typename
                price
                weight
                upc
              }
            } =>
            {
              ... on Product {
                shippingEstimate
              }
            }
          },
        },
      },
    },
    "#);
    insta::assert_snapshot!(format!("{}", sonic_rs::to_string_pretty(&query_plan).unwrap_or_default()), @r#"
    {
      "kind": "QueryPlan",
      "node": {
        "kind": "Sequence",
        "nodes": [
          {
            "kind": "Fetch",
            "serviceName": "products",
            "operationKind": "query",
            "operation": "{products{__typename upc price weight}}"
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "products"
              },
              "@"
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "inventory",
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!){_entities(representations: $representations){...on Product{shippingEstimate}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "Product",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "price"
                    },
                    {
                      "kind": "Field",
                      "name": "weight"
                    },
                    {
                      "kind": "Field",
                      "name": "upc"
                    }
                  ]
                }
              ]
            }
          }
        ]
      }
    }
    "#);
    Ok(())
}

#[test]
fn two_fields_same_subgraph_same_requirement() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          products {
            shippingEstimate
            shippingEstimate2
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/two_fields_same_subgraph_same_requirement.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products") {
          {
            products {
              __typename
              upc
              price
              weight
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "inventory") {
            {
              ... on Product {
                __typename
                price
                weight
                upc
              }
            } =>
            {
              ... on Product {
                shippingEstimate
                shippingEstimate2
              }
            }
          },
        },
      },
    },
    "#);
    insta::assert_snapshot!(format!("{}", sonic_rs::to_string_pretty(&query_plan).unwrap_or_default()), @r#"
    {
      "kind": "QueryPlan",
      "node": {
        "kind": "Sequence",
        "nodes": [
          {
            "kind": "Fetch",
            "serviceName": "products",
            "operationKind": "query",
            "operation": "{products{__typename upc price weight}}"
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "products"
              },
              "@"
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "inventory",
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!){_entities(representations: $representations){...on Product{shippingEstimate shippingEstimate2}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "Product",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "price"
                    },
                    {
                      "kind": "Field",
                      "name": "weight"
                    },
                    {
                      "kind": "Field",
                      "name": "upc"
                    }
                  ]
                }
              ]
            }
          }
        ]
      }
    }
    "#);
    Ok(())
}

#[test]
fn simple_requires_with_child() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          products {
            shippingEstimate {
              price
            }
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple_requires_with_child.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products") {
          {
            products {
              __typename
              upc
              price
              weight
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "inventory") {
            {
              ... on Product {
                __typename
                price
                weight
                upc
              }
            } =>
            {
              ... on Product {
                shippingEstimate {
                  price
                }
              }
            }
          },
        },
      },
    },
    "#);
    insta::assert_snapshot!(format!("{}", sonic_rs::to_string_pretty(&query_plan).unwrap_or_default()), @r#"
    {
      "kind": "QueryPlan",
      "node": {
        "kind": "Sequence",
        "nodes": [
          {
            "kind": "Fetch",
            "serviceName": "products",
            "operationKind": "query",
            "operation": "{products{__typename upc price weight}}"
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "products"
              },
              "@"
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "inventory",
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!){_entities(representations: $representations){...on Product{shippingEstimate{price}}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "Product",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "price"
                    },
                    {
                      "kind": "Field",
                      "name": "weight"
                    },
                    {
                      "kind": "Field",
                      "name": "upc"
                    }
                  ]
                }
              ]
            }
          }
        ]
      }
    }
    "#);
    Ok(())
}

#[test]
fn keys_mashup() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          b {
            id
            a {
              id
              name
              nameInB
            }
          }
        }"#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/keys-mashup.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "b") {
          {
            b {
              id
              a {
                __typename
                id
                compositeId {
                  two
                  three
                }
              }
            }
          }
        },
        Flatten(path: "b.a.@") {
          Fetch(service: "a") {
            {
              ... on A {
                __typename
                id
              }
            } =>
            {
              ... on A {
                name
              }
            }
          },
        },
        Flatten(path: "b.a.@") {
          Fetch(service: "b") {
            {
              ... on A {
                __typename
                name
                id
                compositeId {
                  two
                  three
                }
              }
            } =>
            {
              ... on A {
                nameInB
              }
            }
          },
        },
      },
    },
    "#);
    insta::assert_snapshot!(format!("{}", sonic_rs::to_string_pretty(&query_plan).unwrap_or_default()), @r#"
    {
      "kind": "QueryPlan",
      "node": {
        "kind": "Sequence",
        "nodes": [
          {
            "kind": "Fetch",
            "serviceName": "b",
            "operationKind": "query",
            "operation": "{b{id a{__typename id compositeId{two three}}}}"
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "b"
              },
              {
                "Field": "a"
              },
              "@"
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "a",
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!){_entities(representations: $representations){...on A{name}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "A",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "id"
                    }
                  ]
                }
              ]
            }
          },
          {
            "kind": "Flatten",
            "path": [
              {
                "Field": "b"
              },
              {
                "Field": "a"
              },
              "@"
            ],
            "node": {
              "kind": "Fetch",
              "serviceName": "b",
              "operationKind": "query",
              "operation": "query($representations:[_Any!]!){_entities(representations: $representations){...on A{nameInB}}}",
              "requires": [
                {
                  "kind": "InlineFragment",
                  "typeCondition": "A",
                  "selections": [
                    {
                      "kind": "Field",
                      "name": "__typename"
                    },
                    {
                      "kind": "Field",
                      "name": "name"
                    },
                    {
                      "kind": "Field",
                      "name": "id"
                    },
                    {
                      "kind": "Field",
                      "name": "compositeId",
                      "selections": [
                        {
                          "kind": "Field",
                          "name": "two"
                        },
                        {
                          "kind": "Field",
                          "name": "three"
                        }
                      ]
                    }
                  ]
                }
              ]
            }
          }
        ]
      }
    }
    "#);
    Ok(())
}

#[test]
fn deep_requires() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          feed {
            author {
              id
            }
          }
        }"#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/deep-requires.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            feed {
              __typename
              id
            }
          }
        },
        Flatten(path: "feed.@") {
          Fetch(service: "b") {
            {
              ... on Post {
                __typename
                id
              }
            } =>
            {
              ... on Post {
                comments(limit: 3) {
                  __typename
                  id
                }
              }
            }
          },
        },
        Flatten(path: "feed.@.comments.@") {
          Fetch(service: "a") {
            {
              ... on Comment {
                __typename
                id
              }
            } =>
            {
              ... on Comment {
                authorId
              }
            }
          },
        },
        Flatten(path: "feed.@") {
          Fetch(service: "b") {
            {
              ... on Post {
                __typename
                comments {
                  authorId
                }
                id
              }
            } =>
            {
              ... on Post {
                author {
                  id
                }
              }
            }
          },
        },
      },
    },
    "#);

    Ok(())
}

#[test]
/// related: https://github.com/graphql-hive/router/issues/1070
///
/// this test confirms that a re-entry `_entities`
fn requires_reentry_selects_entity_typename() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          productSearchResult(partialCriteria: "partialCriteria") {
            bestOffer {
              price
            }
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/nested-key-requires-reentry.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "subgraph-a") {
          {
            productSearchResult(partialCriteria: "partialCriteria") {
              __typename
              searchCriteria {
                __typename
                partialCriteria
              }
            }
          }
        },
        Flatten(path: "productSearchResult.searchCriteria") {
          Fetch(service: "subgraph-b") {
            {
              ... on ProductSearchCriteria {
                __typename
                partialCriteria
              }
            } =>
            {
              ... on ProductSearchCriteria {
                fullCriteria
              }
            }
          },
        },
        Flatten(path: "productSearchResult") {
          Fetch(service: "subgraph-a") {
            {
              ... on ProductSearchResultResponse {
                __typename
                searchCriteria {
                  fullCriteria
                  partialCriteria
                }
              }
            } =>
            {
              ... on ProductSearchResultResponse {
                bestOffer {
                  price
                }
              }
            }
          },
        },
      },
    },
    "#);

    Ok(())
}

/// related: https://github.com/graphql-hive/router/issues/1539
///
/// `Order.name` requires `grade`, and `grade` requires `sku`.
/// Each of them sits on an `Order` that came out of an `_entities` fetch,
/// so each required field should be added to the fetch that already resolves its parent.
#[test]
fn chained_requires_after_entity_hop() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          user {
            orders {
              name
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/chained-requires-after-hop.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "users") {
          {
            user {
              __typename
              id
            }
          }
        },
        Flatten(path: "user") {
          Fetch(service: "orders") {
            {
              ... on User {
                __typename
                id
              }
            } =>
            {
              ... on User {
                orders {
                  __typename
                  id
                  sku
                }
              }
            }
          },
        },
        Flatten(path: "user.orders.@") {
          Fetch(service: "grading") {
            {
              ... on Order {
                __typename
                sku
                id
              }
            } =>
            {
              ... on Order {
                grade
              }
            }
          },
        },
        Flatten(path: "user.orders.@") {
          Fetch(service: "catalog") {
            {
              ... on Order {
                __typename
                grade
                id
              }
            } =>
            {
              ... on Order {
                name
              }
            }
          },
        },
      },
    },
    "#);

    Ok(())
}

/// Related: https://github.com/graphql-hive/router/issues/1539
///
/// `@requires(fields: "sku weight")`, where `sku` comes from the subgraph that resolved the parent,
/// and `weight` from a third one.
/// Only `sku` can be added to the parent fetch.
/// `weight` still needs a fetch of its own.
#[test]
fn requires_from_two_subgraphs_after_entity_hop() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          user {
            orders {
              name
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-from-two-subgraphs.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "users") {
          {
            user {
              __typename
              id
            }
          }
        },
        Flatten(path: "user") {
          Fetch(service: "orders") {
            {
              ... on User {
                __typename
                id
              }
            } =>
            {
              ... on User {
                orders {
                  __typename
                  id
                  sku
                }
              }
            }
          },
        },
        Flatten(path: "user.orders.@") {
          Fetch(service: "warehouse") {
            {
              ... on Order {
                __typename
                id
              }
            } =>
            {
              ... on Order {
                weight
              }
            }
          },
        },
        Flatten(path: "user.orders.@") {
          Fetch(service: "catalog") {
            {
              ... on Order {
                __typename
                sku
                weight
                id
              }
            } =>
            {
              ... on Order {
                name
              }
            }
          },
        },
      },
    },
    "#);

    Ok(())
}

/// Related: https://github.com/graphql-hive/router/issues/1539
///
/// The `@requires` sits two entity hops down (`user -> cart -> orders`).
/// The required field should go into the fetch that resolved the last hop.
#[test]
fn requires_after_two_entity_hops() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          user {
            cart {
              orders {
                name
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-after-two-hops.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            user {
              __typename
              id
            }
          }
        },
        Flatten(path: "user") {
          Fetch(service: "b") {
            {
              ... on User {
                __typename
                id
              }
            } =>
            {
              ... on User {
                cart {
                  __typename
                  id
                }
              }
            }
          },
        },
        Flatten(path: "user.cart") {
          Fetch(service: "c") {
            {
              ... on Cart {
                __typename
                id
              }
            } =>
            {
              ... on Cart {
                orders {
                  __typename
                  id
                  sku
                }
              }
            }
          },
        },
        Flatten(path: "user.cart.orders.@") {
          Fetch(service: "catalog") {
            {
              ... on Order {
                __typename
                sku
                id
              }
            } =>
            {
              ... on Order {
                name
              }
            }
          },
        },
      },
    },
    "#);

    Ok(())
}

// `shippingEstimate` in `shipping` requires `weight` from `inventory`, so `shipping` gets called
// again for it with its key `id sku`. The product came from `products`, which has no `sku`, it
// only came in through `catalog` on the way to `shipping`. So the key comes from the call to
// `shipping`, not from `products`, which can't resolve it.
#[test]
fn requires_reenters_with_a_key_its_source_lacks() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ product { shippingEstimate } }");
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-reentry-key-from-elsewhere.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products") {
          {
            product {
              __typename
              id
            }
          }
        },
        Flatten(path: "product") {
          Fetch(service: "catalog") {
            {
              ... on Product {
                __typename
                id
              }
            } =>
            {
              ... on Product {
                sku
              }
            }
          },
        },
        Flatten(path: "product") {
          Fetch(service: "inventory") {
            {
              ... on Product {
                __typename
                sku
              }
            } =>
            {
              ... on Product {
                weight
              }
            }
          },
        },
        Flatten(path: "product") {
          Fetch(service: "shipping") {
            {
              ... on Product {
                __typename
                id
                sku
                weight
              }
            } =>
            {
              ... on Product {
                shippingEstimate
              }
            }
          },
        },
      },
    },
    "#);

    Ok(())
}

// The same, but `shipping` is also called for `carrier`, so that call stays its own step and the
// key is added to its output. `inventory` then waits for `shipping` too, though `sku` from
// `catalog` is enough for it.
#[test]
fn requires_reenters_with_a_key_its_source_lacks_from_a_call_of_its_own(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ product { carrier shippingEstimate } }");
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-reentry-key-from-elsewhere.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products") {
          {
            product {
              __typename
              id
            }
          }
        },
        Flatten(path: "product") {
          Fetch(service: "catalog") {
            {
              ... on Product {
                __typename
                id
              }
            } =>
            {
              ... on Product {
                sku
              }
            }
          },
        },
        Flatten(path: "product") {
          Fetch(service: "inventory") {
            {
              ... on Product {
                __typename
                sku
              }
            } =>
            {
              ... on Product {
                weight
              }
            }
          },
        },
        Flatten(path: "product") {
          Fetch(service: "shipping") {
            {
              ... on Product {
                __typename
                id
                sku
                weight
              }
            } =>
            {
              ... on Product {
                carrier
                shippingEstimate
              }
            }
          },
        },
      },
    },
    "#);

    Ok(())
}

// `shipping` has two keys, `id sku` and `upc`. `products` can't resolve the first one, it has no
// `sku`, but it has `upc`. So `shipping` gets called again with `upc` read from `products`.
#[test]
fn requires_reenters_with_a_key_its_source_has() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ product { shippingEstimate } }");
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-reentry-key-two-keys.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products") {
          {
            product {
              __typename
              upc
            }
          }
        },
        Flatten(path: "product") {
          Fetch(service: "inventory") {
            {
              ... on Product {
                __typename
                upc
              }
            } =>
            {
              ... on Product {
                weight
              }
            }
          },
        },
        Flatten(path: "product") {
          Fetch(service: "shipping") {
            {
              ... on Product {
                __typename
                weight
                upc
              }
            } =>
            {
              ... on Product {
                shippingEstimate
              }
            }
          },
        },
      },
    },
    "#);

    Ok(())
}

// `shipping` is keyed by `id sku region`, and no other subgraph has all three: `sku` comes from
// `catalog` and `region` from `regions`. They're all in the response before the call to
// `shipping` though, so `shipping` gets called once, after `inventory`, with what's there.
#[test]
fn requires_reenters_with_a_key_from_more_than_one_subgraph() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ product { carrier shippingEstimate } }");
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-reentry-key-split.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products") {
          {
            product {
              __typename
              id
            }
          }
        },
        Parallel {
          Flatten(path: "product") {
            Fetch(service: "regions") {
              {
                ... on Product {
                  __typename
                  id
                }
              } =>
              {
                ... on Product {
                  region
                }
              }
            },
          },
          Flatten(path: "product") {
            Fetch(service: "catalog") {
              {
                ... on Product {
                  __typename
                  id
                }
              } =>
              {
                ... on Product {
                  sku
                }
              }
            },
          },
        },
        Flatten(path: "product") {
          Fetch(service: "inventory") {
            {
              ... on Product {
                __typename
                sku
              }
            } =>
            {
              ... on Product {
                weight
              }
            }
          },
        },
        Flatten(path: "product") {
          Fetch(service: "shipping") {
            {
              ... on Product {
                __typename
                id
                sku
                region
                weight
              }
            } =>
            {
              ... on Product {
                carrier
                shippingEstimate
              }
            }
          },
        },
      },
    },
    "#);

    Ok(())
}

// Like `requires_reenters_with_a_key_its_source_lacks_from_a_call_of_its_own`, with `carrier`
// under `@include`. It still goes to the one call to `shipping`, under its condition.
#[test]
fn requires_reenters_with_a_key_its_source_lacks_next_to_a_conditional_field(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        "query ($a: Boolean!) { product { carrier @include(if: $a) shippingEstimate } }",
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-reentry-key-from-elsewhere.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products") {
          {
            product {
              __typename
              id
            }
          }
        },
        Flatten(path: "product") {
          Fetch(service: "catalog") {
            {
              ... on Product {
                __typename
                id
              }
            } =>
            {
              ... on Product {
                sku
              }
            }
          },
        },
        Flatten(path: "product") {
          Fetch(service: "inventory") {
            {
              ... on Product {
                __typename
                sku
              }
            } =>
            {
              ... on Product {
                weight
              }
            }
          },
        },
        BatchFetch(service: "shipping") {
          {
            _e0 {
              paths: [
                "product"
              ]
              {
                ... on Product {
                  __typename
                  weight
                  id
                  sku
                }
              }
            }
            _e1(if: $a) {
              paths: [
                "product"
              ]
              {
                ... on Product {
                  __typename
                  id
                  sku
                }
              }
            }
          }
          {
            _e0: _entities(representations: $__batch_reps_0) {
              ... on Product {
                shippingEstimate
              }
            }
            _e1: _entities(representations: $__batch_reps_1) {
              ... on Product {
                carrier
              }
            }
          }
        },
      },
    },
    "#);

    Ok(())
}

#[test]
fn leaf_skips_requires_when_another_subgraph_has_it_plain() -> Result<(), Box<dyn Error>> {
    init_logger();
    // `a` has `shipping` but needs `weight` from `b` for it, `c` has it with nothing needed:
    // going to `c` is one entity call instead of two
    let document = parse_operation(
        r#"
        query {
          products {
            shipping
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-or-plain.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            products {
              __typename
              id
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "c") {
            {
              ... on Product {
                __typename
                id
              }
            } =>
            {
              ... on Product {
                shipping
              }
            }
          },
        },
      },
    },
    "#);
    Ok(())
}

/// `reviews` needs `username` from `accounts` to resolve `reviewsUrl`. `accounts` hands `username`
/// over next to `sellerRating`, and the seller's `id` with it, so the `reviews` call for `User`
/// reads everything from `accounts` and can share a request with the `reviews` call for `Product`.
/// The next test is the one where the key comes from that other `reviews` call.
#[test]
fn requires_waits_for_the_fetch_with_its_key() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"{ products { reviewCount sellerRating seller { reviewsUrl username } } }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requirement-key-from-another-fetch.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products") {
          {
            products {
              __typename
              id
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "accounts") {
            {
              ... on Product {
                __typename
                id
              }
            } =>
            {
              ... on Product {
                sellerRating
                seller {
                  __typename
                  id
                  username
                }
              }
            }
          },
        },
        BatchFetch(service: "reviews") {
          {
            _e0 {
              paths: [
                "products.@.seller"
              ]
              {
                ... on User {
                  __typename
                  username
                  id
                }
              }
            }
            _e1 {
              paths: [
                "products.@"
              ]
              {
                ... on Product {
                  __typename
                  id
                }
              }
            }
          }
          {
            _e0: _entities(representations: $__batch_reps_0) {
              ... on User {
                reviewsUrl
              }
            }
            _e1: _entities(representations: $__batch_reps_1) {
              ... on Product {
                reviewCount
              }
            }
          }
        },
      },
    },
    "#);
    Ok(())
}

/// Same as the one above, but `accounts` can't take entity calls for `User`, so `username` for
/// the `@requires` comes from `users` whichever way the seller is reached. Then the seller comes
/// from `reviews`, with its `id`, and `accounts` still covers `username`. The `reviews` call for
/// `User` has to wait for the `reviews` call for `Product`, its key is in that response. In one
/// request with it, the representations would go out without `id`.
#[test]
fn requires_waits_for_the_fetch_with_its_key_from_the_same_subgraph() -> Result<(), Box<dyn Error>>
{
    init_logger();
    let document = parse_operation(
        r#"{ products { reviewCount sellerRating seller { reviewsUrl username } } }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requirement-key-from-another-fetch-no-entity-call.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products") {
          {
            products {
              __typename
              id
            }
          }
        },
        Parallel {
          Flatten(path: "products.@") {
            Fetch(service: "accounts") {
              {
                ... on Product {
                  __typename
                  id
                }
              } =>
              {
                ... on Product {
                  sellerRating
                  seller {
                    username
                  }
                }
              }
            },
          },
          Flatten(path: "products.@") {
            Fetch(service: "reviews") {
              {
                ... on Product {
                  __typename
                  id
                }
              } =>
              {
                ... on Product {
                  reviewCount
                  seller {
                    __typename
                    id
                  }
                }
              }
            },
          },
        },
        Flatten(path: "products.@.seller") {
          Fetch(service: "reviews") {
            {
              ... on User {
                __typename
                username
                id
              }
            } =>
            {
              ... on User {
                reviewsUrl
              }
            }
          },
        },
      },
    },
    "#);
    Ok(())
}

/// `score` in `d` requires `p` and `q`. `p` is in `b` and `c`, `q` only in `c`. `topB` starts in
/// `b`, so `b` gives `p` with no trip of its own. `top.related` gets to a `Product` through `b`
/// and back. What one of them picks for `p` mustn't change what the other picks, whichever field
/// comes first.
#[test]
fn requires_provider_does_not_depend_on_an_earlier_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let plan = |query: &str| -> Result<serde_json::Value, Box<dyn Error>> {
        let plan = build_query_plan_with_defaults(
            "fixture/tests/requires-provider-after-revisit.supergraph.graphql",
            parse_operation(query),
        )?;
        Ok(serde_json::to_value(&plan)?)
    };

    let alone = plan("{ topB { score } }")?;
    let after = plan("{ top { related { score } } topB { score } }")?;
    let before = plan("{ topB { score } top { related { score } } }")?;

    assert_eq!(providers_of(&alone, &["topB"], "p"), ["b"]);
    assert_eq!(providers_of(&after, &["topB"], "p"), ["b"]);
    assert_eq!(providers_of(&before, &["topB"], "p"), ["b"]);

    Ok(())
}

/// The services a fetch reads `field` from for the objects at `path`.
fn providers_of(plan: &serde_json::Value, path: &[&str], field: &str) -> Vec<String> {
    use serde_json::Value;

    fn is_word(char: char) -> bool {
        char.is_alphanumeric() || char == '_'
    }
    // the selection set right after the word `marker`, braces included
    fn block_after<'a>(text: &'a str, marker: &str) -> Option<&'a str> {
        let start = text.match_indices(marker).find_map(|(index, _)| {
            let end = index + marker.len();
            let before = text[..index].chars().next_back().is_some_and(is_word);
            let after = text[end..].chars().next().is_some_and(is_word);
            (!before && !after).then_some(end)
        })?;
        let open = start + text[start..].find('{')?;
        let mut depth = 0;
        for (index, char) in text[open..].char_indices() {
            match char {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => continue,
            }
            if depth == 0 {
                return Some(&text[open..=open + index]);
            }
        }
        None
    }
    fn reads(selections: Option<&str>, field: &str) -> bool {
        selections.is_some_and(|selections| {
            selections
                .split(|char| !is_word(char))
                .any(|word| word == field)
        })
    }
    fn keys(path: &Value) -> Vec<String> {
        path.as_array()
            .into_iter()
            .flatten()
            .filter_map(|segment| segment.get("Field").and_then(Value::as_str))
            .map(str::to_string)
            .collect()
    }
    fn walk(node: &Value, at: &[String], want: &[String], field: &str, out: &mut Vec<String>) {
        match node {
            Value::Object(map) => {
                let service = || map["serviceName"].as_str().unwrap_or_default().to_string();
                let operation = map
                    .get("operation")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                match map.get("kind").and_then(Value::as_str) {
                    Some("Flatten") => walk(&map["node"], &keys(&map["path"]), want, field, out),
                    Some("Fetch") => {
                        let selections = if at.is_empty() {
                            // a root fetch, the field sits under the root field
                            let marker = want.first().map(String::as_str).unwrap_or_default();
                            block_after(operation, marker)
                        } else if at == want {
                            block_after(operation, "_entities")
                        } else {
                            None
                        };
                        if reads(selections, field) {
                            out.push(service());
                        }
                    }
                    Some("BatchFetch") => {
                        for alias in map["entityBatch"]["aliases"]
                            .as_array()
                            .into_iter()
                            .flatten()
                        {
                            let at_path = alias["paths"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .any(|path| keys(path) == want);
                            let name = alias["alias"].as_str().unwrap_or_default();
                            let marker = format!("{name}: _entities");
                            if at_path && reads(block_after(operation, &marker), field) {
                                out.push(service());
                            }
                        }
                    }
                    _ => map
                        .values()
                        .for_each(|value| walk(value, at, want, field, out)),
                }
            }
            Value::Array(items) => items
                .iter()
                .for_each(|item| walk(item, at, want, field, out)),
            _ => {}
        }
    }

    let want: Vec<String> = path.iter().map(|key| key.to_string()).collect();
    let mut out = Vec::new();
    walk(plan, &[], &want, field, &mut out);
    out.sort();
    out.dedup();
    out
}

/// `u4` requires `u3`, which only `a` has. Getting `u` from `b` means a trip to `a` for `u3`
/// and another to `b` for `u4`. Getting it from `a` reads `u3` right there, a wave less.
#[test]
fn requires_from_subgraph_the_object_comes_from() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          t {
            t1
            u {
              u4
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-from-fetched-subgraph.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "root") {
          {
            t {
              __typename
              id
            }
          }
        },
        Flatten(path: "t") {
          Fetch(service: "a") {
            {
              ... on T {
                __typename
                id
              }
            } =>
            {
              ... on T {
                u {
                  __typename
                  id
                  u3
                }
                t1
              }
            }
          },
        },
        Flatten(path: "t.u") {
          Fetch(service: "b") {
            {
              ... on U {
                __typename
                u3
                id
              }
            } =>
            {
              ... on U {
                u4
              }
            }
          },
        },
      },
    },
    "#);
    Ok(())
}

/// `score` on the `@interfaceObject` in `scoring` requires `tag`, which `objects` and `extra`
/// both have. `objectAccounts` gets to an `Admin` through `objects`, so reading `tag` there is
/// no extra trip, `accounts` doesn't go through either. Both get to the same node, and what one
/// picks mustn't go to the other, whichever field comes first. Composed with Apollo's composer:
/// the Guild one doesn't take a field shared by two `@interfaceObject`s.
#[test]
fn requires_provider_follows_where_the_object_came_from() -> Result<(), Box<dyn Error>> {
    init_logger();
    let plan = |query: &str| -> Result<serde_json::Value, Box<dyn Error>> {
        let plan = build_query_plan_with_defaults(
            "fixture/tests/requires-provider-by-object-sources.supergraph.graphql",
            parse_operation(query),
        )?;
        Ok(serde_json::to_value(&plan)?)
    };
    let accounts = "accounts { ... on Admin { score } }";
    let object_accounts = "objectAccounts { ... on Admin { score } }";

    for query in [
        format!("{{ {accounts} }}"),
        format!("{{ {accounts} {object_accounts} }}"),
        format!("{{ {object_accounts} {accounts} }}"),
    ] {
        assert_eq!(
            providers_of(&plan(&query)?, &["accounts"], "tag"),
            ["extra"],
            "{query}"
        );
    }
    for query in [
        format!("{{ {object_accounts} }}"),
        format!("{{ {accounts} {object_accounts} }}"),
        format!("{{ {object_accounts} {accounts} }}"),
    ] {
        assert_eq!(
            providers_of(&plan(&query)?, &["objectAccounts"], "tag"),
            ["objects"],
            "{query}"
        );
    }

    Ok(())
}

/// `Order`'s key in orders is `resolvable: false`, so no entity call goes there, and orders
/// can't get the `weight` its `@requires` reads. `total` and `shippingCost` come from pricing,
/// which can, `weight` from shipping first. The planner used to pick orders for them and fail
/// with "Failed to find Satisfiable Key".
#[test]
fn requires_field_in_a_subgraph_without_a_resolvable_key() -> Result<(), Box<dyn Error>> {
    init_logger();
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-in-unenterable-subgraph.supergraph.graphql",
        parse_operation("{ orders { id total shippingCost } }"),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "orders") {
          {
            orders {
              __typename
              id
            }
          }
        },
        Flatten(path: "orders.@") {
          Fetch(service: "shipping") {
            {
              ... on Order {
                __typename
                id
              }
            } =>
            {
              ... on Order {
                weight
              }
            }
          },
        },
        Flatten(path: "orders.@") {
          Fetch(service: "pricing") {
            {
              ... on Order {
                __typename
                id
                weight
              }
            } =>
            {
              ... on Order {
                total
                shippingCost
              }
            }
          },
        },
      },
    },
    "#);

    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-in-unenterable-subgraph.supergraph.graphql",
        parse_operation("{ orders { id shippingCost } }"),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "orders") {
          {
            orders {
              __typename
              id
            }
          }
        },
        Flatten(path: "orders.@") {
          Fetch(service: "shipping") {
            {
              ... on Order {
                __typename
                id
              }
            } =>
            {
              ... on Order {
                weight
              }
            }
          },
        },
        Flatten(path: "orders.@") {
          Fetch(service: "pricing") {
            {
              ... on Order {
                __typename
                weight
                id
              }
            } =>
            {
              ... on Order {
                shippingCost
              }
            }
          },
        },
      },
    },
    "#);
    Ok(())
}
