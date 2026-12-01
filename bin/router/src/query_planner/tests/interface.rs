use crate::query_planner::{
    tests::testkit::{
        build_query_plan_from_sdl, build_query_plan_with_defaults, init_logger, read_supergraph,
    },
    utils::parsing::parse_operation,
};
use std::error::Error;

/// Tests querying the `node` interface field using two different aliases (`account` and `chat`).
/// Verifies that aliases work correctly when querying the same interface field with different IDs.
#[test]
fn node_query_with_aliases_on_interface_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          account: node(id: "a1") {
            __typename
          }
          chat: node(id: "c1") {
            __typename
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/corrupted-supergraph-node-id.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Fetch(service: "a") {
        {
          account: node(id: "a1") {
            ...a
          }
          chat: node(id: "c1") {
            ...a
          }
        }
        fragment a on Node {
          __typename
        }
      },
    },
    "#);

    Ok(())
}

/// Tests querying the `node` interface field with inline fragments for concrete object types (`Account` and `Chat`).
/// Verifies that inline fragments on specific object types are handled correctly when returned from an interface field.
#[test]
fn node_query_with_inline_fragments_on_object_types() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          account: node(id: "a1") {
            ... on Account {
              id
              username
            }
          }
          chat: node(id: "c1") {
            ... on Chat {
              id
              text
            }
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/corrupted-supergraph-node-id.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Parallel {
        Fetch(service: "b") {
          {
            chat: node(id: "c1") {
              __typename
              ... on Chat {
                id
                text
              }
            }
          }
        },
        Fetch(service: "a") {
          {
            account: node(id: "a1") {
              __typename
              ... on Account {
                id
                username
              }
            }
          }
        },
      },
    },
    "#);

    Ok(())
}

/// Tests querying the `node` interface field with inline fragments for types that do not match the actual type of the returned object.
/// Verifies that fragments for non-matching types do not cause errors and are handled gracefully.
#[test]
fn node_query_with_cross_type_inline_fragments() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          account: node(id: "a1") {
            ... on Chat {
              id
            }
          }
          chat: node(id: "c1") {
            ... on Account {
              id
            }
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/corrupted-supergraph-node-id.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Parallel {
        Fetch(service: "a") {
          {
            chat: node(id: "c1") {
              __typename
              ... on Account {
                id
              }
            }
          }
        },
        Fetch(service: "b") {
          {
            account: node(id: "a1") {
              __typename
              ... on Chat {
                id
              }
            }
          }
        },
      },
    },
    "#);

    Ok(())
}

/// Tests querying the `node` interface field with both `__typename` and cross-type inline fragments.
/// Verifies that `__typename` is always available and that fragments for non-matching types are handled correctly.
#[test]
fn node_query_with_typename_and_cross_type_fragments() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          account: node(id: "a1") {
            __typename
            ... on Chat {
              id
            }
          }
          chat: node(id: "c1") {
            __typename
            ... on Account {
              id
            }
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/corrupted-supergraph-node-id.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Parallel {
        Fetch(service: "a") {
          {
            chat: node(id: "c1") {
              __typename
              ... on Account {
                id
              }
            }
          }
        },
        Fetch(service: "b") {
          {
            account: node(id: "a1") {
              __typename
              ... on Chat {
                id
              }
            }
          }
        },
      },
    },
    "#);

    Ok(())
}

/// Tests querying the `chat` object field directly by ID.
/// Verifies that direct object type queries (not through an interface) are resolved as expected.
#[test]
fn direct_object_query_chat_by_id() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          chat(id: "c1") {
            id
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/corrupted-supergraph-node-id.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Fetch(service: "b") {
        {
          chat(id: "c1") {
            id
          }
        }
      },
    },
    "#);

    Ok(())
}

/// Tests querying the `account` object field directly by ID.
/// Verifies that direct object type queries (not through an interface) are resolved as expected.
#[test]
fn direct_object_query_account_by_id() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          account(id: "a1") {
            id
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/corrupted-supergraph-node-id.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Fetch(service: "a") {
        {
          account(id: "a1") {
            id
          }
        }
      },
    },
    "#);

    Ok(())
}

/// Tests querying the `chat` object field with a nested `account` object field.
/// Verifies that nested object fields are resolved correctly in the query plan.
#[test]
fn object_query_with_nested_object_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          chat(id: "c1") {
            id
            text
            account {
              id
            }
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/corrupted-supergraph-node-id.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "b") {
          {
            chat(id: "c1") {
              __typename
              id
              text
            }
          }
        },
        Flatten(path: "chat") {
          Fetch(service: "a") {
            {
              ... on Chat {
                __typename
                id
              }
            } =>
            {
              ... on Chat {
                account {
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

/// Tests querying the `account` object field with a nested `chats` list field.
/// Verifies that nested list fields are resolved correctly in the query plan.
#[test]
fn object_query_with_nested_list_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          account(id: "a1") {
            id
            username
            chats {
              id
            }
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/corrupted-supergraph-node-id.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            account(id: "a1") {
              __typename
              id
              username
            }
          }
        },
        Flatten(path: "account") {
          Fetch(service: "b") {
            {
              ... on Account {
                __typename
                id
              }
            } =>
            {
              ... on Account {
                chats {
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

/// Tests querying the `node` interface field for the `id` field directly.
/// Verifies that an error is returned if no subgraph resolves `id` for all object types implementing the interface.
#[test]
fn node_query_with_id_on_interface_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          node(id: "a1") {
            id
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/corrupted-supergraph-node-id.supergraph.graphql",
        document,
    );

    // By definition @shareable means: QP can pick any field to resolve data, it shouldn't matter which one is used.
    // Performing type expansion and fetching data from two subgraphs breaks that rule.
    assert!(query_plan.is_err());

    Ok(())
}

/// Tests querying the `node` interface field with multiple inline fragments for different possible types (`Chat` and `Account`).
/// Verifies that an error is returned if the required fields cannot be resolved for all possible types.
#[test]
fn node_query_with_multiple_type_fragments() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          node(id: "a1") {
            ... on Chat {
              id
            }
            ... on Account {
              id
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/corrupted-supergraph-node-id.supergraph.graphql",
        document,
    );

    assert!(query_plan.is_err());

    Ok(())
}

/// Tests querying the `node` interface field with both a direct `id` field and an inline fragment for a mismatched type.
/// Verifies that an error is returned if the required fields cannot be resolved for all possible types.
#[test]
fn node_query_with_id_and_cross_type_fragment_overlap() -> Result<(), Box<dyn Error>> {
    init_logger();
    // By definition @shareable means: QP can pick any field to resolve data, it shouldn't matter which one is used.
    // Performing type expansion and fetching data from two subgraphs breaks that rule.
    let document = parse_operation(
        r#"
        query {
          account: node(id: "a1") {
            id
            ... on Chat {
              id
            }
          }
          chat: node(id: "c1") {
            __typename
            ... on Account {
              id
            }
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/corrupted-supergraph-node-id.supergraph.graphql",
        document,
    );

    assert!(query_plan.is_err());

    Ok(())
}

#[test]
fn type_expand_interface_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          products {
            id
            reviews {
              id
            }
          }
        }
      ,
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/abstract-types.supergraph.graphql",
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
          Fetch(service: "reviews") {
            {
              ... on Book {
                __typename
                id
              }
              ... on Magazine {
                __typename
                id
              }
            } =>
            {
              ... on Book {
                reviews {
                  ...a
                }
              }
              ... on Magazine {
                reviews {
                  ...a
                }
              }
            }
            fragment a on Review {
              id
            }
          },
        },
      },
    },
    "#);

    Ok(())
}

#[test]
fn requires_on_field_with_args_test() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          book: similar(id: "p1") {
            id
            sku
            delivery(zip: "1234") {
              fastestDelivery
              estimatedDelivery
            }
          }
          magazine: similar(id: "p2") {
            id
            sku
            delivery(zip: "1234") {
              fastestDelivery
              estimatedDelivery
            }
          }
        }
      ,
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/abstract-types.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "products") {
          {
            book: similar(id: "p1") {
              ...a
            }
            magazine: similar(id: "p2") {
              ...a
            }
          }
          fragment a on Product {
            __typename
            id
            sku
            dimensions {
              weight
              size
            }
          }
        },
        BatchFetch(service: "inventory") {
          {
            _e0 {
              paths: [
                "book.@"
                "magazine.@"
              ]
              {
                ... on Book {
                  __typename
                  dimensions {
                    size
                    weight
                  }
                  id
                }
                ... on Magazine {
                  __typename
                  dimensions {
                    size
                    weight
                  }
                  id
                }
              }
            }
          }
          {
            _e0: _entities(representations: $__batch_reps_0) {
              ... on Book {
                delivery(zip: "1234") {
                  ...a
                }
              }
              ... on Magazine {
                delivery(zip: "1234") {
                  ...a
                }
              }
            }
          }
          fragment a on DeliveryEstimates {
            fastestDelivery
            estimatedDelivery
          }
        },
      },
    },
    "#);

    Ok(())
}

#[test]
fn nested_interface_field_with_inline_fragments() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($title: Boolean = true) {
          products {
            id
            reviews {
              product {
                id
                ... on Book @include(if: $title) {
                  title
                }
                ... on Magazine {
                  sku
                }
              }
            }
          }
        }
      ,
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/abstract-types.supergraph.graphql",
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
          Fetch(service: "reviews") {
            {
              ... on Book {
                __typename
                id
              }
              ... on Magazine {
                __typename
                id
              }
            } =>
            {
              ... on Book {
                reviews {
                  ...a
                }
              }
              ... on Magazine {
                reviews {
                  ...a
                }
              }
            }
            fragment a on Review {
              product {
                __typename
                id
              }
            }
          },
        },
        Parallel {
          Flatten(path: "products.@.reviews.@.product|[Magazine]") {
            Fetch(service: "products") {
              {
                ... on Magazine {
                  __typename
                  id
                }
              } =>
              {
                ... on Magazine {
                  sku
                }
              }
            },
          },
          Flatten(path: "products.@.reviews.@.product|[Book]") {
            Fetch(service: "books", if: $title) {
              {
                ... on Book {
                  __typename
                  id
                }
              } =>
              {
                ... on Book {
                  title
                }
              }
            },
          },
        },
      },
    },
    "#);

    Ok(())
}

#[test]
fn nested_interface_field_with_redundant_inline_fragments() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($title: Boolean = true) {
          products {
            id
            reviews {
              product {
                id
                ... on Book @include(if: $title) {
                  title
                  ... on Book {
                    sku
                  }
                }
                ... on Magazine {
                  sku
                }
              }
            }
          }
        }
      ,
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/abstract-types.supergraph.graphql",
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
          Fetch(service: "reviews") {
            {
              ... on Book {
                __typename
                id
              }
              ... on Magazine {
                __typename
                id
              }
            } =>
            {
              ... on Book {
                reviews {
                  ...a
                }
              }
              ... on Magazine {
                reviews {
                  ...a
                }
              }
            }
            fragment a on Review {
              product {
                __typename
                id
              }
            }
          },
        },
        Parallel {
          BatchFetch(service: "products") {
            {
              _e0 {
                paths: [
                  "products.@.reviews.@.product|[Magazine]"
                ]
                {
                  ... on Magazine {
                    __typename
                    id
                  }
                }
              }
              _e1(if: $title) {
                paths: [
                  "products.@.reviews.@.product|[Book]"
                ]
                {
                  ... on Book {
                    __typename
                    id
                  }
                }
              }
            }
            {
              _e0: _entities(representations: $__batch_reps_0) {
                ... on Magazine {
                  sku
                }
              }
              _e1: _entities(representations: $__batch_reps_1) {
                ... on Book {
                  sku
                }
              }
            }
          },
          Flatten(path: "products.@.reviews.@.product|[Book]") {
            Fetch(service: "books", if: $title) {
              {
                ... on Book {
                  __typename
                  id
                }
              } =>
              {
                ... on Book {
                  title
                }
              }
            },
          },
        },
      },
    },
    "#);

    Ok(())
}

/// Same as above, but `Book` is renamed to `Tome` so it sorts after `Magazine`. Batching then
/// declares an empty `Magazine` slot on the conditional `Tome` step before merging, and that slot
/// used to get its own `... on Magazine @include(if: $title) { }`, an empty selection set.
#[test]
fn nested_interface_field_with_redundant_inline_fragments_other_type_order(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let supergraph =
        read_supergraph("fixture/tests/abstract-types.supergraph.graphql").replace("Book", "Tome");
    let document = parse_operation(
        r#"
        query ($title: Boolean = true) {
          products {
            id
            reviews {
              product {
                id
                ... on Tome @include(if: $title) {
                  title
                  ... on Tome {
                    sku
                  }
                }
                ... on Magazine {
                  sku
                }
              }
            }
          }
        }
      "#,
    );
    let query_plan = build_query_plan_from_sdl(
        &supergraph,
        document,
        Default::default(),
        Default::default(),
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
          Fetch(service: "reviews") {
            {
              ... on Magazine {
                __typename
                id
              }
              ... on Tome {
                __typename
                id
              }
            } =>
            {
              ... on Magazine {
                reviews {
                  ...a
                }
              }
              ... on Tome {
                reviews {
                  ...a
                }
              }
            }
            fragment a on Review {
              product {
                __typename
                id
              }
            }
          },
        },
        Parallel {
          BatchFetch(service: "products") {
            {
              _e0 {
                paths: [
                  "products.@.reviews.@.product|[Magazine]"
                ]
                {
                  ... on Magazine {
                    __typename
                    id
                  }
                }
              }
              _e1(if: $title) {
                paths: [
                  "products.@.reviews.@.product|[Tome]"
                ]
                {
                  ... on Tome {
                    __typename
                    id
                  }
                }
              }
            }
            {
              _e0: _entities(representations: $__batch_reps_0) {
                ... on Magazine {
                  sku
                }
              }
              _e1: _entities(representations: $__batch_reps_1) {
                ... on Tome {
                  sku
                }
              }
            }
          },
          Flatten(path: "products.@.reviews.@.product|[Tome]") {
            Fetch(service: "books", if: $title) {
              {
                ... on Tome {
                  __typename
                  id
                }
              } =>
              {
                ... on Tome {
                  title
                }
              }
            },
          },
        },
      },
    },
    "#);

    Ok(())
}

/// `Book` and `Movie` plan the same way, but only `Book` is in books, which has `Person.name`.
/// `author` has selections, so a path through books can win for `name`, and `Movie`s can't go
/// there: the two aren't planned together, and only `Book`s are sent to books as `Book`s.
#[test]
fn types_grouped_only_where_both_are_for_a_field_with_selections() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        "{ media { ... on Book { author { name } } ... on Movie { author { name } } } }",
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/grouped-types-field-with-selections.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "catalog") {
          {
            media {
              __typename
              ... on Movie {
                author {
                  __typename
                  id
                }
              }
              ... on Book {
                __typename
                id
              }
            }
          }
        },
        BatchFetch(service: "books") {
          {
            _e0 {
              paths: [
                "media.@|[Book]"
              ]
              {
                ... on Book {
                  __typename
                  id
                }
              }
            }
            _e1 {
              paths: [
                "media.@|[Movie].author"
              ]
              {
                ... on Person {
                  __typename
                  id
                }
              }
            }
          }
          {
            _e0: _entities(representations: $__batch_reps_0) {
              ... on Book {
                author {
                  ...a
                }
              }
            }
            _e1: _entities(representations: $__batch_reps_1) {
              ... on Person {
                ...a
              }
            }
          }
          fragment a on Person {
            name
          }
        },
      },
    },
    "#);

    Ok(())
}

/// `media` is `[Book]` in a and `[Media]` in b, so it holds `Book`s only: a can't return a
/// `Movie` there. `... on Movie` gets `__typename` only, in b too, and the rest, a field of the
/// interface among it, is read in a.
#[test]
fn interface_field_narrowed_in_a_subgraph_gets_no_other_types_there() -> Result<(), Box<dyn Error>>
{
    init_logger();
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-field-narrowed.supergraph.graphql",
        parse_operation("{ media { ... on Movie { length } ... on Book { title } } }"),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            ... on Book {
              title
            }
          }
        }
      },
    },
    "#);

    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-field-narrowed.supergraph.graphql",
        parse_operation("{ media { ... on Book { title } } }"),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            ... on Book {
              title
            }
          }
        }
      },
    },
    "#);

    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-field-narrowed.supergraph.graphql",
        parse_operation("{ media { id ... on Movie { length } } }"),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            id
          }
        }
      },
    },
    "#);

    Ok(())
}

/// `Shelf.media` is `[Book]` in a and `[Media]` in b. A field of the interface itself, or `Book`'s
/// own, is in a, where the shelf comes from: one fetch, with `... on Book` kept, the field's type
/// is `Media`. With `Movie` written first, planned with `Book`, a's objects can only be `Book`s,
/// so a's path stays in, like with `Book` first, though b's covers both.
#[test]
fn interface_field_narrowed_under_an_entity_reads_its_fields_there() -> Result<(), Box<dyn Error>> {
    init_logger();
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-field-narrowed-under-entity.supergraph.graphql",
        parse_operation("{ shelf { media { id } } }"),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Fetch(service: "a") {
        {
          shelf {
            media {
              id
            }
          }
        }
      },
    },
    "#);

    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-field-narrowed-under-entity.supergraph.graphql",
        parse_operation("{ shelf { media { id ... on Book { title } } } }"),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Fetch(service: "a") {
        {
          shelf {
            media {
              __typename
              id
              ... on Book {
                title
              }
            }
          }
        }
      },
    },
    "#);

    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-field-narrowed-under-entity.supergraph.graphql",
        parse_operation("{ shelf { media { ... on Movie { title } ... on Book { title } } } }"),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Fetch(service: "a") {
        {
          shelf {
            media {
              __typename
              ... on Book {
                title
              }
            }
          }
        }
      },
    },
    "#);

    Ok(())
}

/// `media` is `[Readable]` in a, an interface `Book` implements, and `[Media]` in b. a's
/// `media` leads to `Readable`, with the move to `Book`.
#[test]
fn interface_field_narrowed_to_another_interface() -> Result<(), Box<dyn Error>> {
    init_logger();
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-field-narrowed-to-interface.supergraph.graphql",
        parse_operation("{ media { ... on Book { pages } } }"),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            ... on Book {
              pages
            }
          }
        }
      },
    },
    "#);

    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-field-narrowed-to-interface.supergraph.graphql",
        parse_operation("{ media { id ... on Movie { length } } }"),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            id
          }
        }
      },
    },
    "#);

    Ok(())
}

fn narrowed_plans(supergraph: &str, operations: &[&str]) -> Result<Vec<String>, Box<dyn Error>> {
    operations
        .iter()
        .map(|operation| {
            let query_plan = build_query_plan_with_defaults(
                &format!("fixture/tests/{supergraph}.supergraph.graphql"),
                parse_operation(operation),
            )?;
            Ok(format!("{operation}\n{query_plan}"))
        })
        .collect()
}

/// `narrowed_plans`, once each operation is checked to fetch the same with the subgraphs renamed
/// so they sort the other way.
pub(super) fn plans_under_both_namings(
    supergraph: &str,
    operations: &[&str],
) -> Result<Vec<String>, Box<dyn Error>> {
    use super::generated::{names_back, plan, same_fetches, with_subgraphs_reversed};
    use crate::query_planner::{planner::Planner, utils::parsing::parse_schema};

    let sdl = std::fs::read_to_string(format!("fixture/tests/{supergraph}.supergraph.graphql"))?;
    let (reversed, renamed, _) = with_subgraphs_reversed(&sdl);
    let planner = Planner::new_from_supergraph(&parse_schema(&sdl), Default::default())
        .map_err(|err| err.to_string())?;
    let reversed = Planner::new_from_supergraph(&parse_schema(&reversed), Default::default())
        .map_err(|err| err.to_string())?;
    operations
        .iter()
        .map(|operation| {
            let first = plan(&planner, operation)?;
            let other = names_back(&plan(&reversed, operation)?, &renamed);
            assert!(
                same_fetches(&format!("{supergraph}.supergraph"), &first, &other),
                "{supergraph}: the subgraph names change what's fetched for {operation}\n{first}\n{other}"
            );
            Ok(format!("{operation}\n{first}"))
        })
        .collect()
}

/// A field one subgraph narrows holds only the types every subgraph that resolves it can return
/// there: a returns `[Book]`, b `[Media]`, so `media` holds `Book`s. A fragment on `Movie` gets
/// `__typename` only, in every subgraph, so a field of the interface beside it is read where the
/// rest is, and neither the subgraphs' names nor a key changes that.
#[test]
fn narrowed_field_holds_the_types_every_subgraph_returns() -> Result<(), Box<dyn Error>> {
    init_logger();
    let mut plans = plans_under_both_namings(
        "interface-field-narrowed-under-entity",
        &[
            "{ shelf { media { ... on Book { title } ... on Movie { title } } } }",
            "{ shelf { media { id ... on Book { title } ... on Movie { title } } } }",
        ],
    )?;
    plans.extend(plans_under_both_namings(
        "interface-field-narrowed",
        &["{ media { ... on Book { id } ... on Movie { id } } }"],
    )?);
    plans.extend(plans_under_both_namings(
        "narrowed-no-interface-keyed",
        &["{ media { id ... on Book { isbn } ... on Movie { title } } }"],
    )?);
    let operation = "{ media { id ... on Book { pages } ... on Movie { id } } }";
    let without_key = plans_under_both_namings("narrowed-sub-no-outer", &[operation])?;
    let with_key = plans_under_both_namings("narrowed-sub-no-outer-keyed", &[operation])?;
    assert_eq!(
        super::generated::fetched(&without_key[0]),
        super::generated::fetched(&with_key[0]),
        "a key changes what's fetched"
    );
    plans.extend(without_key);
    plans.extend(with_key);
    insta::assert_snapshot!(plans.join("\n"), @r#"
    { shelf { media { ... on Book { title } ... on Movie { title } } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          shelf {
            media {
              __typename
              ... on Book {
                title
              }
            }
          }
        }
      },
    },

    { shelf { media { id ... on Book { title } ... on Movie { title } } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          shelf {
            media {
              __typename
              id
              ... on Book {
                title
              }
            }
          }
        }
      },
    },

    { media { ... on Book { id } ... on Movie { id } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            ... on Book {
              id
            }
          }
        }
      },
    },

    { media { id ... on Book { isbn } ... on Movie { title } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            ... on Book {
              isbn
            }
            id
          }
        }
      },
    },

    { media { id ... on Book { pages } ... on Movie { id } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            id
            ... on Book {
              pages
            }
          }
        }
      },
    },

    { media { id ... on Book { pages } ... on Movie { id } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            ... on Book {
              pages
            }
            id
          }
        }
      },
    },
    "#);
    Ok(())
}

/// A conditional `... on Media` around fields of a field one subgraph narrows: the narrowed
/// field's node is still named after the interface, so the wrapper stays, with its condition.
#[test]
fn conditional_interface_wrapper_under_a_narrowed_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let mut plans = narrowed_plans(
        "interface-field-narrowed",
        &[
            "query($v: Boolean!) { media { ... on Media @include(if: $v) { id } } }",
            "query($v: Boolean!) { media { ... on Media @include(if: $v) { id ... on Movie { length } } } }",
        ],
    )?;
    plans.extend(narrowed_plans(
        "interface-field-narrowed-under-entity",
        &["query($v: Boolean!) { shelf { media { ... on Media @include(if: $v) { id } } } }"],
    )?);
    plans.extend(narrowed_plans(
        "interface-field-narrowed-to-interface",
        &["query($v: Boolean!) { media { ... on Media @include(if: $v) { id } } }"],
    )?);
    insta::assert_snapshot!(plans.join("\n"), @r#"
    query($v: Boolean!) { media { ... on Media @include(if: $v) { id } } }
    QueryPlan {
      Fetch(service: "a") {
        query ($v:Boolean!) {
          media {
            ... on Media @include(if: $v) {
              id
            }
          }
        }
      },
    },

    query($v: Boolean!) { media { ... on Media @include(if: $v) { id ... on Movie { length } } } }
    QueryPlan {
      Fetch(service: "a") {
        query ($v:Boolean!) {
          media {
            ... on Media @include(if: $v) {
              __typename
              id
            }
          }
        }
      },
    },

    query($v: Boolean!) { shelf { media { ... on Media @include(if: $v) { id } } } }
    QueryPlan {
      Fetch(service: "a") {
        query ($v:Boolean!) {
          shelf {
            media {
              ... on Media @include(if: $v) {
                id
              }
            }
          }
        }
      },
    },

    query($v: Boolean!) { media { ... on Media @include(if: $v) { id } } }
    QueryPlan {
      Fetch(service: "a") {
        query ($v:Boolean!) {
          media {
            ... on Media @include(if: $v) {
              id
            }
          }
        }
      },
    },
    "#);
    Ok(())
}

/// A fragment with a condition under a narrowed field, or under a conditional field, still gets
/// the `__typename` the response needs to tell what the objects are.
#[test]
fn conditional_fragment_under_a_narrowed_field_gets_its_typename() -> Result<(), Box<dyn Error>> {
    init_logger();
    let mut plans = narrowed_plans(
        "interface-field-narrowed",
        &[
            "query($v: Boolean!) { media { ... on Book @include(if: $v) { title } } }",
            "query($x: Boolean!) { media @include(if: $x) { ... on Book { title } } }",
        ],
    )?;
    plans.extend(narrowed_plans(
        "interface-field-narrowed-under-entity",
        &["query($v: Boolean!) { shelf { media { ... on Book @include(if: $v) { title } } } }"],
    )?);
    insta::assert_snapshot!(plans.join("\n"), @r#"
    query($v: Boolean!) { media { ... on Book @include(if: $v) { title } } }
    QueryPlan {
      Fetch(service: "a") {
        query ($v:Boolean!) {
          media {
            __typename
            ... on Book {
              title @include(if: $v)
            }
          }
        }
      },
    },

    query($x: Boolean!) { media @include(if: $x) { ... on Book { title } } }
    QueryPlan {
      Fetch(service: "a", if: $x) {
        query ($x:Boolean!) {
          media @include(if: $x) {
            __typename
            ... on Book {
              title
            }
          }
        }
      },
    },

    query($v: Boolean!) { shelf { media { ... on Book @include(if: $v) { title } } } }
    QueryPlan {
      Fetch(service: "a") {
        query ($v:Boolean!) {
          shelf {
            media {
              __typename
              ... on Book {
                title @include(if: $v)
              }
            }
          }
        }
      },
    },
    "#);
    Ok(())
}

/// The subgraph that narrows the field sorts after the wide one: `... on Book` still goes
/// through it, `isbn` is only there. Under an entity it takes one fetch, whichever subgraph sorts
/// first.
#[test]
fn narrowed_field_in_a_subgraph_that_sorts_last() -> Result<(), Box<dyn Error>> {
    init_logger();
    let mut plans = narrowed_plans(
        "interface-field-narrowed-wide-first",
        &["{ media { ... on Book { isbn } } }"],
    )?;
    plans.extend(plans_under_both_namings(
        "interface-field-narrowed-under-entity",
        &[
            "{ shelf { media { ... on Book { title } } } }",
            "{ shelf { media { ... on Movie { title } ... on Book { title } } } }",
        ],
    )?);
    insta::assert_snapshot!(plans.join("\n"), @r#"
    { media { ... on Book { isbn } } }
    QueryPlan {
      Fetch(service: "b") {
        {
          media {
            __typename
            ... on Book {
              isbn
            }
          }
        }
      },
    },

    { shelf { media { ... on Book { title } } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          shelf {
            media {
              __typename
              ... on Book {
                title
              }
            }
          }
        }
      },
    },

    { shelf { media { ... on Movie { title } ... on Book { title } } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          shelf {
            media {
              __typename
              ... on Book {
                title
              }
            }
          }
        }
      },
    },
    "#);
    Ok(())
}

/// c requires `media { ... on Book { title } }`, and a, where the shelf comes from, narrows
/// `media` to `[Book]`.
#[test]
fn requires_with_a_fragment_through_a_narrowed_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let plans = narrowed_plans("interface-field-narrowed-requires", &["{ shelf { x } }"])?;
    insta::assert_snapshot!(plans.join("\n"), @r#"
    { shelf { x } }
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            shelf {
              __typename
              id
              media {
                __typename
                ... on Book {
                  title
                }
              }
            }
          }
        },
        Flatten(path: "shelf") {
          Fetch(service: "c") {
            {
              ... on Shelf {
                __typename
                media {
                  ... on Book {
                    title
                  }
                }
                id
              }
            } =>
            {
              ... on Shelf {
                x
              }
            }
          },
        },
      },
    },
    "#);
    Ok(())
}

/// a narrows `media` to `[Book]` and provides `title` on it. The provided fields are read on
/// `Book`, the type a has there. `media` holds `Book`s only, so `... on Movie` is read nowhere.
#[test]
fn provides_on_a_narrowed_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let plans = narrowed_plans(
        "interface-field-narrowed-provides",
        &[
            "{ media { title } }",
            "{ media { ... on Book { title } } }",
            "{ media { ... on Movie { title } ... on Book { title aOnly } } }",
        ],
    )?;
    insta::assert_snapshot!(plans.join("\n"), @r#"
    { media { title } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            ... on Book {
              title
            }
          }
        }
      },
    },

    { media { ... on Book { title } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            ... on Book {
              title
            }
          }
        }
      },
    },

    { media { ... on Movie { title } ... on Book { title aOnly } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            ... on Book {
              aOnly
              title
            }
          }
        }
      },
    },
    "#);
    // `pages` is only on `Book`, the type a has there
    let plans = narrowed_plans(
        "interface-field-narrowed-provides-own-field",
        &["{ media { ... on Book { title pages } } }"],
    )?;
    insta::assert_snapshot!(plans.join("\n"), @r#"
    { media { ... on Book { title pages } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            ... on Book {
              title
              pages
            }
          }
        }
      },
    },
    "#);
    Ok(())
}

/// `books` is `[Book]` in a, `next: Media` isn't narrowed anywhere. Under `next` the objects can
/// be any type of `Media`, so `Movie` gets its `title` too, whichever fragment comes first.
#[test]
fn interface_field_under_a_narrowed_field_is_not_narrowed() -> Result<(), Box<dyn Error>> {
    init_logger();
    let plans = narrowed_plans(
        "interface-field-narrowed-next",
        &[
            "{ books { next { ... on Movie { title } ... on Book { title } } } }",
            "{ books { next { ... on Book { title } ... on Movie { title } } } }",
            "{ books { ... on Book { title } next { id } } }",
        ],
    )?;
    insta::assert_snapshot!(plans.join("\n"), @r#"
    { books { next { ... on Movie { title } ... on Book { title } } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          books {
            next {
              __typename
              ... on Book {
                title
              }
              ... on Movie {
                title
              }
            }
          }
        }
      },
    },

    { books { next { ... on Book { title } ... on Movie { title } } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          books {
            next {
              __typename
              ... on Book {
                title
              }
              ... on Movie {
                title
              }
            }
          }
        }
      },
    },

    { books { ... on Book { title } next { id } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          books {
            __typename
            ... on Book {
              title
            }
            next {
              id
            }
          }
        }
      },
    },
    "#);
    // two narrowed fields in a: `books: [Book]` and `Shelf.top: Book`
    let plans = narrowed_plans(
        "interface-field-narrowed-two",
        &[
            "{ books { next { ... on Movie { title } ... on Book { title } } } }",
            "{ shelf { top { next { ... on Movie { title } } } } }",
        ],
    )?;
    insta::assert_snapshot!(plans.join("\n"), @r#"
    { books { next { ... on Movie { title } ... on Book { title } } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          books {
            next {
              __typename
              ... on Book {
                title
              }
              ... on Movie {
                title
              }
            }
          }
        }
      },
    },

    { shelf { top { next { ... on Movie { title } } } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          shelf {
            top {
              next {
                __typename
                ... on Movie {
                  title
                }
              }
            }
          }
        }
      },
    },
    "#);
    Ok(())
}

/// a returns `[Book]` without defining `Media`. Its `media` still leads to `Book`, with the
/// interface's fields read there, and no `... on Media` goes to a.
#[test]
fn narrowed_field_in_a_subgraph_without_the_interface() -> Result<(), Box<dyn Error>> {
    init_logger();
    let mut plans = narrowed_plans(
        "narrowed-no-interface-keyless",
        &[
            "{ media { ... on Book { isbn } } }",
            "{ media { id ... on Book { isbn } } }",
            "{ media { id ... on Movie { id } } }",
            "query($v: Boolean!) { media { ... on Media @skip(if: $v) { id } } }",
        ],
    )?;
    plans.extend(narrowed_plans(
        "narrowed-no-interface-keyed",
        &["{ media { ... on Book { isbn } } }"],
    )?);
    insta::assert_snapshot!(plans.join("\n"), @r#"
    { media { ... on Book { isbn } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            ... on Book {
              isbn
            }
          }
        }
      },
    },

    { media { id ... on Book { isbn } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            ... on Book {
              isbn
            }
            id
          }
        }
      },
    },

    { media { id ... on Movie { id } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            id
          }
        }
      },
    },

    query($v: Boolean!) { media { ... on Media @skip(if: $v) { id } } }
    QueryPlan {
      Fetch(service: "a") {
        query ($v:Boolean!) {
          media {
            __typename
            ... on Book {
              id @skip(if: $v)
            }
          }
        }
      },
    },

    { media { ... on Book { isbn } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            ... on Book {
              isbn
            }
          }
        }
      },
    },
    "#);
    Ok(())
}

/// a defines `Media` and returns `[Book]`, but `Book` doesn't implement `Media` there and has no
/// `title`. The interface's fields are read on `Book` in a, so `title` goes to b.
#[test]
fn narrowed_field_whose_type_does_not_implement_the_interface_there() -> Result<(), Box<dyn Error>>
{
    init_logger();
    let plans = narrowed_plans(
        "narrowed-not-implemented-here",
        &[
            "{ media { title } }",
            "{ media { title ... on Book { isbn } } }",
            "{ media { id ... on Book { isbn } } }",
        ],
    )?;
    insta::assert_snapshot!(plans.join("\n"), @r#"
    { media { title } }
    QueryPlan {
      Fetch(service: "b") {
        {
          media {
            title
          }
        }
      },
    },

    { media { title ... on Book { isbn } } }
    QueryPlan {
      Parallel {
        Fetch(service: "a") {
          {
            media {
              __typename
              ... on Book {
                isbn
              }
            }
          }
        },
        Fetch(service: "b") {
          {
            media {
              title
            }
          }
        },
      },
    },

    { media { id ... on Book { isbn } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            ... on Book {
              isbn
            }
            id
          }
        }
      },
    },
    "#);
    Ok(())
}

/// a returns `[Readable]` without defining `Media`. Its `media` moves to the types `Readable`
/// takes in there, so `... on Book` goes through a.
#[test]
fn narrowed_to_an_interface_in_a_subgraph_without_the_outer_one() -> Result<(), Box<dyn Error>> {
    init_logger();
    let mut plans = narrowed_plans(
        "narrowed-sub-no-outer",
        &[
            "{ media { ... on Book { pages } } }",
            "{ media { ... on Readable { pages } } }",
        ],
    )?;
    plans.extend(narrowed_plans(
        "narrowed-sub-no-outer-keyed",
        &["{ media { ... on Book { pages } } }"],
    )?);
    insta::assert_snapshot!(plans.join("\n"), @r#"
    { media { ... on Book { pages } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            ... on Book {
              pages
            }
          }
        }
      },
    },

    { media { ... on Readable { pages } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            ... on Book {
              pages
            }
          }
        }
      },
    },

    { media { ... on Book { pages } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            ... on Book {
              pages
            }
          }
        }
      },
    },
    "#);
    Ok(())
}

/// a returns `[Book]`, b `[Media]`, so `media` holds `Book`s only and `... on Movie` gets
/// `__typename` only. `id`, a field of the interface, is read in a with `isbn`, whichever
/// subgraph sorts first.
#[test]
fn interface_field_beside_fragments_read_with_them() -> Result<(), Box<dyn Error>> {
    init_logger();
    let operation = "{ media { id ... on Book { isbn } ... on Movie { title } } }";
    let mut plans = plans_under_both_namings("narrowed-no-interface-keyed", &[operation])?;
    plans.extend(narrowed_plans(
        "narrowed-subinterface",
        &["{ media { id ... on Book { pages } ... on Movie { title } } }"],
    )?);
    insta::assert_snapshot!(plans.join("\n"), @r#"
    { media { id ... on Book { isbn } ... on Movie { title } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            ... on Book {
              isbn
            }
            id
          }
        }
      },
    },

    { media { id ... on Book { pages } ... on Movie { title } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            ... on Book {
              pages
            }
            id
          }
        }
      },
    },
    "#);
    Ok(())
}

/// `media` is a shareable interface field with fragments on two types, so each candidate path is
/// checked by planning the fragments on it. Planning cancelled during that check comes back as
/// cancelled, not as "no paths found".
#[test]
fn cancelled_while_checking_a_shareable_interface_field() -> Result<(), Box<dyn Error>> {
    use crate::query_planner::{
        graph::edge::PlannerOverrideContext, utils::cancellation::tests::cancel_at_check,
    };
    init_logger();
    let supergraph =
        read_supergraph("fixture/tests/narrowed-no-interface-keyed.supergraph.graphql");
    let operation = "{ media { id ... on Book { isbn } ... on Movie { title } } }";
    for checks in 1.. {
        let _cancelling = cancel_at_check(checks);
        match build_query_plan_from_sdl(
            &supergraph,
            parse_operation(operation),
            PlannerOverrideContext::default(),
            Default::default(),
        ) {
            // the count ran out after planning was done
            Ok(_) => return Ok(()),
            Err(error) => assert!(
                error.to_string().ends_with("cancelled"),
                "at check {checks}: {error}"
            ),
        }
    }
    unreachable!()
}

/// `Product` isn't an entity and lives only in `a`, but `ProductDimension.weight` is only in `b`.
/// The planner has to go through `Book` and `Magazine`, each jumps to `b` by its key.
#[test]
fn interface_field_value_type_from_another_subgraph() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          products {
            dimensions {
              size
              weight
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-value-type-explosion.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            products {
              __typename
              ... on Book {
                __typename
                id
              }
              ... on Magazine {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "b") {
            {
              ... on Book {
                __typename
                id
              }
              ... on Magazine {
                __typename
                id
              }
            } =>
            {
              ... on Book {
                dimensions {
                  ...a
                }
              }
              ... on Magazine {
                dimensions {
                  ...a
                }
              }
            }
            fragment a on ProductDimension {
              weight
              size
            }
          },
        },
      },
    },
    "#);

    Ok(())
}

/// Same as above, but `Product` lives in `a` and `b`. `b` has `ProductDimension.weight`, `a` doesn't.
/// `Query.products` is only in `a`, so the planner reaches `Product` in `a` and has to go
/// through `Book` and `Magazine` to get to `b`.
#[test]
fn interface_in_two_subgraphs_field_value_type_from_one_of_them() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          products {
            dimensions {
              size
              weight
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-value-type-explosion-shared-interface.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    QueryPlan {
      Sequence {
        Fetch(service: "a") {
          {
            products {
              __typename
              ... on Book {
                __typename
                id
              }
              ... on Magazine {
                __typename
                id
              }
            }
          }
        },
        Flatten(path: "products.@") {
          Fetch(service: "b") {
            {
              ... on Book {
                __typename
                id
              }
              ... on Magazine {
                __typename
                id
              }
            } =>
            {
              ... on Book {
                dimensions {
                  ...a
                }
              }
              ... on Magazine {
                dimensions {
                  ...a
                }
              }
            }
            fragment a on ProductDimension {
              weight
              size
            }
          },
        },
      },
    },
    "#);

    Ok(())
}

/// `weight` is under 14 keyless `related: [Product]` fields. Only the field nearest to it is
/// asked on each implementation, the ones above it stay as they are: splitting all of them
/// copies the selection three times a level, which took minutes to plan.
#[test]
fn interface_field_from_another_subgraph_deep_under_keyless_interfaces(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let depth = 14;
    let operation = format!(
        "{{ products {{ {}dimensions {{ weight }} {}}} }}",
        "related { ".repeat(depth),
        "} ".repeat(depth)
    );
    let started = std::time::Instant::now();
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-value-type-explosion-nested.supergraph.graphql",
        parse_operation(&operation),
    )?;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );
    let fetches = query_plan.to_string().matches("Fetch(").count();
    assert_eq!(fetches, 2, "{query_plan}");
    Ok(())
}

/// a narrows `media` to `[Book]` without defining `Media`, b has `Media` but not `isbn`, and
/// there's no key between them. `... on Media @skip(if: $v)` can't stay on a's node, there's no
/// `Media` there to write it on, but `media` holds only `Book`s, so a reads it as
/// `... on Book @skip(if: $v)` and fetches everything. The same with `media: [Readable]`, an
/// interface a defines and `Book` alone implements.
#[test]
fn conditional_fragment_under_a_narrowed_field_goes_on_the_type_it_holds(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let mut plans = plans_under_both_namings(
        "narrowed-no-interface-keyless",
        &[
            "query($v: Boolean!) { media { ... on Media @skip(if: $v) { id } ... on Book { isbn } } }",
            "query($v: Boolean!) { media { ... on Media @include(if: $v) { id } ... on Book { isbn } } }",
        ],
    )?;
    plans.extend(plans_under_both_namings(
        "narrowed-sub-no-outer",
        &["query($v: Boolean!) { media { ... on Media @include(if: $v) { id } ... on Book { pages } } }"],
    )?);
    insta::assert_snapshot!(plans.join("\n"), @r#"
    query($v: Boolean!) { media { ... on Media @skip(if: $v) { id } ... on Book { isbn } } }
    QueryPlan {
      Fetch(service: "a") {
        query ($v:Boolean!) {
          media {
            __typename
            ... on Book {
              id @skip(if: $v)
              isbn
            }
          }
        }
      },
    },

    query($v: Boolean!) { media { ... on Media @include(if: $v) { id } ... on Book { isbn } } }
    QueryPlan {
      Fetch(service: "a") {
        query ($v:Boolean!) {
          media {
            __typename
            ... on Book {
              id @include(if: $v)
              isbn
            }
          }
        }
      },
    },

    query($v: Boolean!) { media { ... on Media @include(if: $v) { id } ... on Book { pages } } }
    QueryPlan {
      Fetch(service: "a") {
        query ($v:Boolean!) {
          media {
            __typename
            ... on Book {
              id @include(if: $v)
              pages
            }
          }
        }
      },
    },
    "#);
    Ok(())
}

/// a took `media` over from b, a's `media: [Readable]` holds `Book` and `Magazine`, and a has
/// no `Media`. `... on Media @include(if: $v)` can't be written in a, but every object there is
/// a `Readable`, so it goes as `... on Readable @include(if: $v)`.
#[test]
fn conditional_fragment_under_a_narrowed_field_goes_on_the_interface_it_returns(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let plans = plans_under_both_namings(
        "narrowed-sub-no-outer-two-held",
        &[
            "query($v: Boolean!) { media { ... on Media @include(if: $v) { id } } }",
            "query($v: Boolean!) { media { ... on Media @skip(if: $v) { id ... on Magazine { pages } } } }",
        ],
    )?;
    insta::assert_snapshot!(plans.join("\n"), @r#"
    query($v: Boolean!) { media { ... on Media @include(if: $v) { id } } }
    QueryPlan {
      Fetch(service: "a") {
        query ($v:Boolean!) {
          media {
            ... on Readable @include(if: $v) {
              id
            }
          }
        }
      },
    },

    query($v: Boolean!) { media { ... on Media @skip(if: $v) { id ... on Magazine { pages } } } }
    QueryPlan {
      Fetch(service: "a") {
        query ($v:Boolean!) {
          media {
            ... on Readable @skip(if: $v) {
              __typename
              id
              ... on Magazine {
                pages
              }
            }
          }
        }
      },
    },
    "#);
    Ok(())
}

/// Normalization drops the always-skipped `aOnly` and leaves `... on Book @include(if: $v)`
/// empty under `media`, a shareable field that returns an interface. An empty fragment has
/// nothing to resolve, so it doesn't rule out a path that reads `title` on its own.
#[test]
fn emptied_fragment_under_a_shareable_interface_field_rules_out_no_path(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let plans = plans_under_both_namings(
        "interface-field-narrowed-provides",
        &["query($v: Boolean!) { media { title ... on Book @include(if: $v) { aOnly @include(if: false) } } }"],
    )?;
    insta::assert_snapshot!(plans.join("\n"), @r#"
    query($v: Boolean!) { media { title ... on Book @include(if: $v) { aOnly @include(if: false) } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
            ... on Book {
              title
            }
          }
        }
      },
    },
    "#);
    Ok(())
}

/// Normalization leaves only `... on Book @include(if: $v)`, emptied, under `media`. The field
/// is still in the response, so it's read with `__typename`.
#[test]
fn field_with_only_emptied_fragments_reads_its_typename() -> Result<(), Box<dyn Error>> {
    init_logger();
    let plans = plans_under_both_namings(
        "interface-field-narrowed-provides",
        &["query($v: Boolean!) { media { ... on Book @include(if: $v) { aOnly @include(if: false) } } }"],
    )?;
    insta::assert_snapshot!(plans.join("\n"), @r#"
    query($v: Boolean!) { media { ... on Book @include(if: $v) { aOnly @include(if: false) } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            __typename
          }
        }
      },
    },
    "#);
    Ok(())
}

/// A narrowed node keeps a conditional fragment on the type it holds even where b keeps it too,
/// and whichever path comes first: a reads `isbn` or `pages` with the rest in one fetch, where
/// b alone has no key to get them.
#[test]
fn conditional_fragment_under_a_narrowed_field_in_any_path_order() -> Result<(), Box<dyn Error>> {
    init_logger();
    let mut plans = plans_under_both_namings(
        "narrowed-no-interface-keyed",
        &["query($v: Boolean!) { media { ... on Media @include(if: $v) { id } ... on Book { isbn } } }"],
    )?;
    plans.extend(plans_under_both_namings(
        "narrowed-no-interface-keyless",
        &["query($v: Boolean!) { media { ... on Media @skip(if: $v) { id ... on Book { isbn } } } }"],
    )?);
    plans.extend(plans_under_both_namings(
        "narrowed-sub-no-outer",
        &[
            "query($v: Boolean!) { media { ... on Media @skip(if: $v) { id ... on Book { pages } } } }",
            "query($v: Boolean!, $w: Boolean!) { media { id ... on Media @skip(if: $v) { __typename ... on Book @include(if: $w) { pages } } } }",
        ],
    )?);
    insta::assert_snapshot!(plans.join("\n"), @r#"
    query($v: Boolean!) { media { ... on Media @include(if: $v) { id } ... on Book { isbn } } }
    QueryPlan {
      Fetch(service: "a") {
        query ($v:Boolean!) {
          media {
            __typename
            ... on Book {
              isbn
              id @include(if: $v)
            }
          }
        }
      },
    },

    query($v: Boolean!) { media { ... on Media @skip(if: $v) { id ... on Book { isbn } } } }
    QueryPlan {
      Fetch(service: "a") {
        query ($v:Boolean!) {
          media {
            __typename
            ... on Book {
              isbn @skip(if: $v)
              id @skip(if: $v)
            }
          }
        }
      },
    },

    query($v: Boolean!) { media { ... on Media @skip(if: $v) { id ... on Book { pages } } } }
    QueryPlan {
      Fetch(service: "a") {
        query ($v:Boolean!) {
          media {
            __typename
            ... on Book {
              pages @skip(if: $v)
              id @skip(if: $v)
            }
          }
        }
      },
    },

    query($v: Boolean!, $w: Boolean!) { media { id ... on Media @skip(if: $v) { __typename ... on Book @include(if: $w) { pages } } } }
    QueryPlan {
      Fetch(service: "a") {
        query ($v:Boolean!,$w:Boolean!) {
          media {
            __typename
            ... on Book @skip(if: $v) {
              __typename
              ... on Book @include(if: $w) {
                pages
              }
            }
            id
          }
        }
      },
    },
    "#);
    Ok(())
}

/// A conditional fragment nested in a conditional fragment under a narrowed field. a's path is at
/// `Book` (or `Readable`) by then, a type the inner `... on Media` always applies to, and b's is
/// at `Media`. Both keep it, so `id` is read wherever the rest is (#58).
#[test]
fn conditional_fragment_in_a_conditional_fragment_under_a_narrowed_field(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let mut plans = vec![];
    for (supergraph, field) in [
        ("narrowed-no-interface-keyless", "isbn"),
        ("narrowed-no-interface-keyed", "isbn"),
        ("narrowed-sub-no-outer", "pages"),
    ] {
        let operations = [
            "query($a: Boolean!, $b: Boolean!) { media { ... on Media @skip(if: $a) { __typename ... on Media @skip(if: $b) { id } } } }".to_string(),
            "query($a: Boolean!, $b: Boolean!) { media { ...F @skip(if: $a) } } fragment F on Media { __typename ... on Media @skip(if: $b) { id } }".to_string(),
            format!("query($a: Boolean!, $b: Boolean!) {{ media {{ ... on Media @skip(if: $a) {{ ... on Book {{ {field} }} ... on Media @skip(if: $b) {{ id }} }} }} }}"),
        ];
        let operations: Vec<&str> = operations.iter().map(String::as_str).collect();
        plans.push(format!("# {supergraph}"));
        plans.extend(plans_under_both_namings(supergraph, &operations)?);
    }
    insta::assert_snapshot!(plans.join("\n"), @r#"
    # narrowed-no-interface-keyless
    query($a: Boolean!, $b: Boolean!) { media { ... on Media @skip(if: $a) { __typename ... on Media @skip(if: $b) { id } } } }
    QueryPlan {
      Fetch(service: "a") {
        query ($a:Boolean!,$b:Boolean!) {
          media {
            __typename
            ... on Book @skip(if: $a) {
              __typename
              ... on Book @skip(if: $b) {
                id
              }
            }
          }
        }
      },
    },

    query($a: Boolean!, $b: Boolean!) { media { ...F @skip(if: $a) } } fragment F on Media { __typename ... on Media @skip(if: $b) { id } }
    QueryPlan {
      Fetch(service: "a") {
        query ($a:Boolean!,$b:Boolean!) {
          media {
            __typename
            ... on Book @skip(if: $a) {
              __typename
              ... on Book @skip(if: $b) {
                id
              }
            }
          }
        }
      },
    },

    query($a: Boolean!, $b: Boolean!) { media { ... on Media @skip(if: $a) { ... on Book { isbn } ... on Media @skip(if: $b) { id } } } }
    QueryPlan {
      Fetch(service: "a") {
        query ($a:Boolean!,$b:Boolean!) {
          media {
            __typename
            ... on Book @skip(if: $a) {
              isbn
              ... on Book @skip(if: $b) {
                id
              }
            }
          }
        }
      },
    },

    # narrowed-no-interface-keyed
    query($a: Boolean!, $b: Boolean!) { media { ... on Media @skip(if: $a) { __typename ... on Media @skip(if: $b) { id } } } }
    QueryPlan {
      Fetch(service: "a") {
        query ($a:Boolean!,$b:Boolean!) {
          media {
            __typename
            ... on Book @skip(if: $a) {
              __typename
              ... on Book @skip(if: $b) {
                id
              }
            }
          }
        }
      },
    },

    query($a: Boolean!, $b: Boolean!) { media { ...F @skip(if: $a) } } fragment F on Media { __typename ... on Media @skip(if: $b) { id } }
    QueryPlan {
      Fetch(service: "a") {
        query ($a:Boolean!,$b:Boolean!) {
          media {
            __typename
            ... on Book @skip(if: $a) {
              __typename
              ... on Book @skip(if: $b) {
                id
              }
            }
          }
        }
      },
    },

    query($a: Boolean!, $b: Boolean!) { media { ... on Media @skip(if: $a) { ... on Book { isbn } ... on Media @skip(if: $b) { id } } } }
    QueryPlan {
      Fetch(service: "a") {
        query ($a:Boolean!,$b:Boolean!) {
          media {
            __typename
            ... on Book @skip(if: $a) {
              isbn
              ... on Book @skip(if: $b) {
                id
              }
            }
          }
        }
      },
    },

    # narrowed-sub-no-outer
    query($a: Boolean!, $b: Boolean!) { media { ... on Media @skip(if: $a) { __typename ... on Media @skip(if: $b) { id } } } }
    QueryPlan {
      Fetch(service: "a") {
        query ($a:Boolean!,$b:Boolean!) {
          media {
            __typename
            ... on Book @skip(if: $a) {
              __typename
              ... on Book @skip(if: $b) {
                id
              }
            }
          }
        }
      },
    },

    query($a: Boolean!, $b: Boolean!) { media { ...F @skip(if: $a) } } fragment F on Media { __typename ... on Media @skip(if: $b) { id } }
    QueryPlan {
      Fetch(service: "a") {
        query ($a:Boolean!,$b:Boolean!) {
          media {
            __typename
            ... on Book @skip(if: $a) {
              __typename
              ... on Book @skip(if: $b) {
                id
              }
            }
          }
        }
      },
    },

    query($a: Boolean!, $b: Boolean!) { media { ... on Media @skip(if: $a) { ... on Book { pages } ... on Media @skip(if: $b) { id } } } }
    QueryPlan {
      Fetch(service: "a") {
        query ($a:Boolean!,$b:Boolean!) {
          media {
            __typename
            ... on Book @skip(if: $a) {
              pages
              ... on Book @skip(if: $b) {
                id
              }
            }
          }
        }
      },
    },
    "#);
    Ok(())
}

/// A fetch to a subgraph names only types that subgraph has. a narrows `media` to `[Book]` and
/// has no `Media`, so the fragment pulled out of the two `media` fields is on `Book` there (#59).
#[test]
fn fragment_pulled_out_of_a_fetch_is_on_a_type_its_subgraph_has() -> Result<(), Box<dyn Error>> {
    init_logger();
    let mut plans = vec![];
    for (supergraph, field) in [
        ("narrowed-no-interface-keyed", "isbn"),
        ("narrowed-no-interface-keyless", "isbn"),
        ("narrowed-sub-no-outer", "pages"),
    ] {
        let operations = [
            "{ media { __typename id } x: media { __typename id } }".to_string(),
            format!("{{ media {{ id ... on Book {{ {field} }} }} x: media {{ id ... on Book {{ {field} }} }} }}"),
        ];
        let operations: Vec<&str> = operations.iter().map(String::as_str).collect();
        plans.push(format!("# {supergraph}"));
        plans.extend(plans_under_both_namings(supergraph, &operations)?);
    }
    insta::assert_snapshot!(plans.join("\n"), @r#"
    # narrowed-no-interface-keyed
    { media { __typename id } x: media { __typename id } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            ...a
          }
          x: media {
            ...a
          }
        }
        fragment a on Book {
          __typename
          id
        }
      },
    },

    { media { id ... on Book { isbn } } x: media { id ... on Book { isbn } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            ...a
          }
          x: media {
            ...a
          }
        }
        fragment a on Book {
          __typename
          ... on Book {
            isbn
          }
          id
        }
      },
    },

    # narrowed-no-interface-keyless
    { media { __typename id } x: media { __typename id } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            ...a
          }
          x: media {
            ...a
          }
        }
        fragment a on Book {
          __typename
          id
        }
      },
    },

    { media { id ... on Book { isbn } } x: media { id ... on Book { isbn } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            ...a
          }
          x: media {
            ...a
          }
        }
        fragment a on Book {
          __typename
          ... on Book {
            isbn
          }
          id
        }
      },
    },

    # narrowed-sub-no-outer
    { media { __typename id } x: media { __typename id } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            ...a
          }
          x: media {
            ...a
          }
        }
        fragment a on Readable {
          __typename
          id
        }
      },
    },

    { media { id ... on Book { pages } } x: media { id ... on Book { pages } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          media {
            ...a
          }
          x: media {
            ...a
          }
        }
        fragment a on Readable {
          __typename
          ... on Book {
            pages
          }
          id
        }
      },
    },
    "#);
    Ok(())
}

/// a narrows `Shelf.media` to `[Book]`, but only `aShelf` gets there: its `Shelf` key isn't
/// resolvable. Under `wideShelf` only b can resolve `media`, and b returns Movies too, so they're
/// read. Under `aShelf` a and b both can, and the field holds Books only.
#[test]
fn narrowed_field_holds_the_types_of_the_subgraphs_it_can_get_to() -> Result<(), Box<dyn Error>> {
    init_logger();
    let operations = [
        "{ wideShelf { media { ... on Movie { title } } } }",
        "{ wideShelf { media { __typename ... on Book { title } ... on Movie { title } } } }",
        "{ aShelf { media { ... on Book { title } ... on Movie { title } } } }",
    ];
    let mut plans = vec!["# narrowed-unreachable-resolver".to_string()];
    plans.extend(plans_under_both_namings(
        "narrowed-unreachable-resolver",
        &operations,
    )?);
    // a's `Shelf` key is on `sku`, which b doesn't have: there's a key edge from b, but no way
    // to take it, so a doesn't count under `wideShelf` either
    plans.push("# narrowed-unusable-key".to_string());
    plans.extend(plans_under_both_namings(
        "narrowed-unusable-key",
        &operations,
    )?);
    insta::assert_snapshot!(plans.join("\n"), @r#"
    # narrowed-unreachable-resolver
    { wideShelf { media { ... on Movie { title } } } }
    QueryPlan {
      Fetch(service: "b") {
        {
          wideShelf {
            media {
              __typename
              ... on Movie {
                title
              }
            }
          }
        }
      },
    },

    { wideShelf { media { __typename ... on Book { title } ... on Movie { title } } } }
    QueryPlan {
      Fetch(service: "b") {
        {
          wideShelf {
            media {
              __typename
              title
            }
          }
        }
      },
    },

    { aShelf { media { ... on Book { title } ... on Movie { title } } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          aShelf {
            media {
              __typename
              ... on Book {
                title
              }
            }
          }
        }
      },
    },

    # narrowed-unusable-key
    { wideShelf { media { ... on Movie { title } } } }
    QueryPlan {
      Fetch(service: "b") {
        {
          wideShelf {
            media {
              __typename
              ... on Movie {
                title
              }
            }
          }
        }
      },
    },

    { wideShelf { media { __typename ... on Book { title } ... on Movie { title } } } }
    QueryPlan {
      Fetch(service: "b") {
        {
          wideShelf {
            media {
              __typename
              title
            }
          }
        }
      },
    },

    { aShelf { media { ... on Book { title } ... on Movie { title } } } }
    QueryPlan {
      Fetch(service: "a") {
        {
          aShelf {
            media {
              __typename
              ... on Book {
                title
              }
            }
          }
        }
      },
    },
    "#);
    Ok(())
}

/// a's `media: [Book]` overrides b's `[Media]` behind `percent(50)`, c always has `[Media]`. With
/// the label on a and c resolve `media` and it holds Books only. With it off b and c do, a
/// says nothing about these objects, and Movies are read.
#[test]
fn narrowed_field_holds_the_types_of_the_subgraphs_override_leaves() -> Result<(), Box<dyn Error>> {
    use crate::query_planner::{graph::PlannerOverrideContext, tests::testkit::build_query_plan};

    init_logger();
    let plans: Vec<String> = [(0.0, "on"), (99.0, "off")]
        .into_iter()
        .map(|(percentage, state)| {
            let query_plan = build_query_plan(
                "fixture/tests/narrowed-override.supergraph.graphql",
                parse_operation(
                    "{ shelf { media { ... on Book { title } ... on Movie { title } } } }",
                ),
                PlannerOverrideContext::from_percentage(percentage),
                Default::default(),
            )?;
            Ok(format!("# label {state}\n{query_plan}"))
        })
        .collect::<Result<_, Box<dyn Error>>>()?;
    insta::assert_snapshot!(plans.join("\n"), @r#"
    # label on
    QueryPlan {
      Sequence {
        Fetch(service: "b") {
          {
            shelf {
              __typename
              id
            }
          }
        },
        Flatten(path: "shelf") {
          Fetch(service: "a") {
            {
              ... on Shelf {
                __typename
                id
              }
            } =>
            {
              ... on Shelf {
                media {
                  __typename
                  ... on Book {
                    title
                  }
                }
              }
            }
          },
        },
      },
    },

    # label off
    QueryPlan {
      Fetch(service: "b") {
        {
          shelf {
            media {
              __typename
              title
            }
          }
        }
      },
    },
    "#);
    Ok(())
}
