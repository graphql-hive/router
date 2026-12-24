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
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { account: node(id: "a1") { ..._s0 } chat: node(id: "c1") { ..._s0 } }
        fragment _s0 on Node { __typename }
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
    fetches
      fetch               after
      [0] a               -
      [1] b               -

    [0] a
      out
        { account: node(id: "a1") { ... on Account { id username } __typename } }

    [1] b
      out
        { chat: node(id: "c1") { ... on Chat { id text } __typename } }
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
    fetches
      fetch               after
      [0] a               -
      [1] b               -

    [0] a
      out
        { chat: node(id: "c1") { ... on Account { id } __typename } }

    [1] b
      out
        { account: node(id: "a1") { ... on Chat { id } __typename } }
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
    fetches
      fetch               after
      [0] a               -
      [1] b               -

    [0] a
      out
        { chat: node(id: "c1") { __typename ... on Account { id } } }

    [1] b
      out
        { account: node(id: "a1") { __typename ... on Chat { id } } }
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
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { chat(id: "c1") { id } }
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
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { account(id: "a1") { id } }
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
    fetches
      fetch               after
      [0] b               -
      [1] a               [0]

    [0] b
      out
        { chat(id: "c1") { id text __typename } }

    [1] a   after [0]
      merge
        chat
      in
        ... on Chat { __typename id }
      out
        ... on Chat { account { id } }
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
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { account(id: "a1") { id username __typename } }

    [1] b   after [0]
      merge
        account
      in
        ... on Account { __typename id }
      out
        ... on Account { chats { id } }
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
    // the old planner refused this one, this one plans it
    insta::assert_snapshot!(query_plan?.to_string(), @r#"
    needs the full planner: 1 spots (1 distinct)
      no usable key at Chat.

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { node(id: "a1") { ... on Account { id } __typename } }
    "#);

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

    // the old planner refused this one, this one plans it
    insta::assert_snapshot!(query_plan?.to_string(), @r#"
    needs the full planner: 1 spots (1 distinct)
      no usable key at Chat.

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { node(id: "a1") { ... on Chat { __typename } ... on Account { id } __typename } }
    "#);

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

    // the old planner refused this one, this one plans it
    insta::assert_snapshot!(query_plan?.to_string(), @r#"
    needs the full planner: 1 spots (1 distinct)
      no usable key at Account.

    fetches
      fetch               after
      [0] a               -
      [1] b               -

    [0] a
      out
        { chat: node(id: "c1") { __typename ... on Account { id } } }

    [1] b
      out
        { account: node(id: "a1") { ... on Chat { id } ... on Chat { id } __typename } }
    "#);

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

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] products        -
      [1] reviews         [0]

    [0] products
      out
        { products { id __typename } }

    [1] reviews   after [0]
      merge
        products.@
      in
        ... on Book { __typename id } ... on Magazine { __typename id }
      out
        ... on Book { reviews { ..._s13 } } ... on Magazine { reviews { ..._s13 } }
        fragment _s13 on Review { id }
    ");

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
    fetches
      fetch               after
      [0] products        -
      [1] inventory       [0]

    [0] products
      out
        { book: similar(id: "p1") { ..._s2 } magazine: similar(id: "p2") { ..._s2 } }
        fragment _s2 on Product { id sku __typename dimensions { size weight } }

    [1] inventory   after [0]
      merge
        book.@
        magazine.@
      in
        ... on Book { __typename id dimensions { size weight } }
        ... on Magazine { __typename id dimensions { size weight } }
      out
        ... on Book { delivery(zip: "1234") { ..._s17 } }
        ... on Magazine { delivery(zip: "1234") { ..._s17 } }
        fragment _s17 on DeliveryEstimates { fastestDelivery estimatedDelivery }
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

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $title: Boolean = true

    fetches
      fetch               after
      [0] products        -
      [1] reviews         [0]
      [2] books           [1]
      [3] products        [1]

    [0] products
      out
        { products { id __typename } }

    [1] reviews   after [0]
      merge
        products.@
      in
        ... on Book { __typename id } ... on Magazine { __typename id }
      out
        ... on Book { reviews { ..._s13 } } ... on Magazine { reviews { ..._s13 } }
        fragment _s13 on Review {
          product {
            id
            ... on Book @include(if: $title) { __typename id }
            ... on Magazine { __typename id }
            __typename
          }
        }
      vars
        $title

    [2] books   after [1]
      merge
        products.@.reviews.@.product
      in
        ... on Book { __typename id }
      out
        ... on Book { ... on Book @include(if: $title) { title } }
      vars
        $title

    [3] products   after [1]
      merge
        products.@.reviews.@.product
      in
        ... on Magazine { __typename id }
      out
        ... on Magazine { sku }
    ");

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

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $title: Boolean = true

    fetches
      fetch               after
      [0] products        -
      [1] reviews         [0]
      [2] books           [1]
      [3] products        [1]

    [0] products
      out
        { products { id __typename } }

    [1] reviews   after [0]
      merge
        products.@
      in
        ... on Book { __typename id } ... on Magazine { __typename id }
      out
        ... on Book { reviews { ..._s13 } } ... on Magazine { reviews { ..._s13 } }
        fragment _s13 on Review {
          product {
            id
            ... on Book @include(if: $title) { __typename id }
            ... on Magazine { __typename id }
            __typename
          }
        }
      vars
        $title

    [2] books   after [1]
      merge
        products.@.reviews.@.product
      in
        ... on Book { __typename id }
      out
        ... on Book { ... on Book @include(if: $title) { title } }
      vars
        $title

    [3] products   after [1]
      merge
        products.@.reviews.@.product
      in
        ... on Book { __typename id } ... on Magazine { __typename id }
      out
        ... on Book { ... on Book @include(if: $title) { sku } } ... on Magazine { sku }
      vars
        $title
    ");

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

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $title: Boolean = true

    fetches
      fetch               after
      [0] products        -
      [1] reviews         [0]
      [2] books           [1]
      [3] products        [1]

    [0] products
      out
        { products { id __typename } }

    [1] reviews   after [0]
      merge
        products.@
      in
        ... on Tome { __typename id } ... on Magazine { __typename id }
      out
        ... on Tome { reviews { ..._s13 } } ... on Magazine { reviews { ..._s13 } }
        fragment _s13 on Review {
          product {
            id
            ... on Tome @include(if: $title) { __typename id }
            ... on Magazine { __typename id }
            __typename
          }
        }
      vars
        $title

    [2] books   after [1]
      merge
        products.@.reviews.@.product
      in
        ... on Tome { __typename id }
      out
        ... on Tome { ... on Tome @include(if: $title) { title } }
      vars
        $title

    [3] products   after [1]
      merge
        products.@.reviews.@.product
      in
        ... on Tome { __typename id } ... on Magazine { __typename id }
      out
        ... on Tome { ... on Tome @include(if: $title) { sku } } ... on Magazine { sku }
      vars
        $title
    ");

    Ok(())
}

/// `Book` and `Movie` plan the same way, and only books has `Person.name`. Both authors are
/// `Person`s keyed by id, so the one `name` fetch takes them all: a `Movie`'s author too, not
/// only a `Book`'s.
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

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] catalog         -
      [1] books           [0]

    [0] catalog
      out
        { media { ... on Book { author { ..._s5 } } ... on Movie { author { ..._s5 } } __typename } }
        fragment _s5 on Person { __typename id }

    [1] books   after [0]
      merge
        media.@.author
      in
        ... on Person { __typename id }
      out
        ... on Person { name }
    ");

    Ok(())
}

/// `media` is `[Book]` in a and `[Media]` in b, so it holds `Book`s only: a can't return a
/// `Movie` there. `... on Movie` is left out of a's request (a fragment on `Movie` under a
/// `[Book]` field isn't valid there), and the rest, a field of the interface among it, is read
/// in a.
#[test]
fn interface_field_narrowed_in_a_subgraph_gets_no_other_types_there() -> Result<(), Box<dyn Error>>
{
    init_logger();
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-field-narrowed.supergraph.graphql",
        parse_operation("{ media { ... on Movie { length } ... on Book { title } } }"),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { title __typename } } }
    ");

    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-field-narrowed.supergraph.graphql",
        parse_operation("{ media { ... on Book { title } } }"),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { title __typename } } }
    ");

    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-field-narrowed.supergraph.graphql",
        parse_operation("{ media { id ... on Movie { length } } }"),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { id __typename } } }
    ");

    Ok(())
}

/// `media` is a shareable interface field with fragments on two types, so each candidate path is
/// checked by planning the fragments on it. Planning cancelled during that check comes back as
/// cancelled, not as "no paths found".
#[test]
fn cancelled_while_checking_a_shareable_interface_field() -> Result<(), Box<dyn Error>> {
    use crate::query_planner::{
        tests::testkit::PlannerOverrideContext, utils::cancellation::tests::cancel_at_check,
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

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        {
          products {
            dimensions { size }
            __typename
            ... on Book { __typename id }
            ... on Magazine { __typename id }
          }
        }

    [1] b   after [0]
      merge
        products.@
      in
        ... on Book { __typename id } ... on Magazine { __typename id }
      out
        ... on Book { dimensions { ..._u16 } } ... on Magazine { dimensions { ..._u16 } }
        fragment _u16 on ProductDimension { weight }
    ");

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

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        {
          products {
            dimensions { size }
            __typename
            ... on Book { __typename id }
            ... on Magazine { __typename id }
          }
        }

    [1] b   after [0]
      merge
        products.@
      in
        ... on Book { __typename id } ... on Magazine { __typename id }
      out
        ... on Book { dimensions { ..._u16 } } ... on Magazine { dimensions { ..._u16 } }
        fragment _u16 on ProductDimension { weight }
    ");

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
    insta::assert_snapshot!(query_plan.to_string(), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        {
          products {
            related {
              related {
                related {
                  related {
                    related {
                      related {
                        related {
                          related {
                            related {
                              related {
                                related {
                                  related {
                                    related {
                                      related {
                                        dimensions { __typename }
                                        __typename
                                        ... on Book { __typename id }
                                        ... on Comic { __typename id }
                                        ... on Magazine { __typename id }
                                      }
                                      __typename
                                    }
                                    __typename
                                  }
                                  __typename
                                }
                                __typename
                              }
                              __typename
                            }
                            __typename
                          }
                          __typename
                        }
                        __typename
                      }
                      __typename
                    }
                    __typename
                  }
                  __typename
                }
                __typename
              }
              __typename
            }
            __typename
          }
        }

    [1] b   after [0]
      merge
        products.@.related.@.related.@.related.@.related.@.related.@.related.@.related.@.related.@.related.@.related.@.related.@.related.@.related.@.related.@
      in
        ... on Book { __typename id } ... on Comic { __typename id } ... on Magazine { __typename id }
      out
        ... on Book { dimensions { ..._u72 } }
        ... on Comic { dimensions { ..._u72 } }
        ... on Magazine { dimensions { ..._u72 } }
        fragment _u72 on ProductDimension { weight }
    ");
    Ok(())
}

/// a's `media: [Book]` overrides b's `[Media]` behind `percent(50)`, c always has `[Media]`. With
/// the label on a and c resolve `media` and it holds Books only. With it off b and c do, a
/// says nothing about these objects, and Movies are read.
#[test]
fn narrowed_field_holds_the_types_of_the_subgraphs_override_leaves() -> Result<(), Box<dyn Error>> {
    use crate::query_planner::{
        tests::testkit::build_query_plan, tests::testkit::PlannerOverrideContext,
    };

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
    insta::assert_snapshot!(plans.join("\n"), @r"
    # label on
    fetches
      fetch               after
      [0] b               -
      [1] a               [0]

    [0] b
      out
        { shelf { __typename id } }

    [1] a   after [0]
      merge
        shelf
      in
        ... on Shelf { __typename id }
      out
        ... on Shelf { media { ... on Book { title __typename } } }

    # label off
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { shelf { media { title __typename } } }
    ");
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

/// `narrowed_plans`: the planner doesn't pick by subgraph name, so there's no second
/// naming to check against anymore
pub(super) fn plans_under_both_namings(
    supergraph: &str,
    operations: &[&str],
) -> Result<Vec<String>, Box<dyn Error>> {
    narrowed_plans(supergraph, operations)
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
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { shelf { media { ... on Book { id __typename } } } }
    ");

    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-field-narrowed-under-entity.supergraph.graphql",
        parse_operation("{ shelf { media { id ... on Book { title } } } }"),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { shelf { media { ... on Book { id title __typename } } } }
    ");

    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-field-narrowed-under-entity.supergraph.graphql",
        parse_operation("{ shelf { media { ... on Movie { title } ... on Book { title } } } }"),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { shelf { media { ... on Book { title __typename } } } }
    ");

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
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Readable { ... on Book { pages } __typename } } }
    ");

    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-field-narrowed-to-interface.supergraph.graphql",
        parse_operation("{ media { id ... on Movie { length } } }"),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Readable { id __typename } } }
    ");

    Ok(())
}

/// A field one subgraph narrows holds only the types every subgraph that resolves it can return
/// there: a returns `[Book]`, b `[Media]`, so `media` holds `Book`s. A fragment on `Movie` is
/// left out, in every subgraph, so a field of the interface beside it is read where the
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
        without_key[0].split_once('\n').map(|(_, plan)| plan),
        with_key[0].split_once('\n').map(|(_, plan)| plan),
        "a key changes what's fetched"
    );
    plans.extend(without_key);
    plans.extend(with_key);
    insta::assert_snapshot!(plans.join("\n"), @r"
    { shelf { media { ... on Book { title } ... on Movie { title } } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { shelf { media { ... on Book { title __typename } } } }

    { shelf { media { id ... on Book { title } ... on Movie { title } } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { shelf { media { ... on Book { id title __typename } } } }

    { media { ... on Book { id } ... on Movie { id } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { id __typename } } }

    { media { id ... on Book { isbn } ... on Movie { title } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { id isbn __typename } } }

    { media { id ... on Book { pages } ... on Movie { id } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Readable { id ... on Book { pages } __typename } } }

    { media { id ... on Book { pages } ... on Movie { id } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Readable { id ... on Book { pages } __typename } } }
    ");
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
    insta::assert_snapshot!(plans.join("\n"), @r"
    query($v: Boolean!) { media { ... on Media @include(if: $v) { id } } }
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { ... on Media @include(if: $v) { id } __typename } } }
      vars
        $v

    query($v: Boolean!) { media { ... on Media @include(if: $v) { id ... on Movie { length } } } }
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { ... on Media @include(if: $v) { id } __typename } } }
      vars
        $v

    query($v: Boolean!) { shelf { media { ... on Media @include(if: $v) { id } } } }
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { shelf { media { ... on Book { ... on Media @include(if: $v) { id } __typename } } } }
      vars
        $v

    query($v: Boolean!) { media { ... on Media @include(if: $v) { id } } }
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Readable { ... on Media @include(if: $v) { id } __typename } } }
      vars
        $v
    ");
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
    insta::assert_snapshot!(plans.join("\n"), @r"
    query($v: Boolean!) { media { ... on Book @include(if: $v) { title } } }
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { ... on Book @include(if: $v) { title } __typename } } }
      vars
        $v

    query($x: Boolean!) { media @include(if: $x) { ... on Book { title } } }
    variables
      $x: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media @include(if: $x) { ... on Book { title __typename } } }
      vars
        $x

    query($v: Boolean!) { shelf { media { ... on Book @include(if: $v) { title } } } }
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { shelf { media { ... on Book { ... on Book @include(if: $v) { title } __typename } } } }
      vars
        $v
    ");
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
    insta::assert_snapshot!(plans.join("\n"), @r"
    { media { ... on Book { isbn } } }
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { media { ... on Book { isbn __typename } } }

    { shelf { media { ... on Book { title } } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { shelf { media { ... on Book { title __typename } } } }

    { shelf { media { ... on Movie { title } ... on Book { title } } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { shelf { media { ... on Book { title __typename } } } }
    ");
    Ok(())
}

/// c requires `media { ... on Book { title } }`, and a, where the shelf comes from, narrows
/// `media` to `[Book]`.
#[test]
fn requires_with_a_fragment_through_a_narrowed_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let plans = narrowed_plans("interface-field-narrowed-requires", &["{ shelf { x } }"])?;
    insta::assert_snapshot!(plans.join("\n"), @r"
    { shelf { x } }
    fetches
      fetch               after
      [0] a               -
      [1] c               [0]

    [0] a
      out
        { shelf { __typename id media { __typename ... on Book { title } } } }

    [1] c   after [0]
      merge
        shelf
      in
        ... on Shelf { __typename id media { __typename ... on Book { title } } }
      out
        ... on Shelf { x }
    ");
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
    insta::assert_snapshot!(plans.join("\n"), @r"
    { media { title } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { title __typename } } }

    { media { ... on Book { title } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { title __typename } } }

    { media { ... on Movie { title } ... on Book { title aOnly } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { title aOnly __typename } } }
    ");
    // `pages` is only on `Book`, the type a has there
    let plans = narrowed_plans(
        "interface-field-narrowed-provides-own-field",
        &["{ media { ... on Book { title pages } } }"],
    )?;
    insta::assert_snapshot!(plans.join("\n"), @r"
    { media { ... on Book { title pages } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { title pages __typename } } }
    ");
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
    insta::assert_snapshot!(plans.join("\n"), @r"
    { books { next { ... on Movie { title } ... on Book { title } } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          books {
            ... on Book { next { ... on Movie { title } ... on Book { title } __typename } __typename }
          }
        }

    { books { next { ... on Book { title } ... on Movie { title } } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          books {
            ... on Book { next { ... on Book { title } ... on Movie { title } __typename } __typename }
          }
        }

    { books { ... on Book { title } next { id } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { books { ... on Book { title next { id __typename } __typename } } }
    ");
    // two narrowed fields in a: `books: [Book]` and `Shelf.top: Book`
    let plans = narrowed_plans(
        "interface-field-narrowed-two",
        &[
            "{ books { next { ... on Movie { title } ... on Book { title } } } }",
            "{ shelf { top { next { ... on Movie { title } } } } }",
        ],
    )?;
    insta::assert_snapshot!(plans.join("\n"), @r"
    { books { next { ... on Movie { title } ... on Book { title } } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          books {
            ... on Book { next { ... on Movie { title } ... on Book { title } __typename } __typename }
          }
        }

    { shelf { top { next { ... on Movie { title } } } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { shelf { top { ... on Book { next { ... on Movie { title } __typename } __typename } } } }
    ");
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
    insta::assert_snapshot!(plans.join("\n"), @r"
    { media { ... on Book { isbn } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { isbn __typename } } }

    { media { id ... on Book { isbn } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { id isbn __typename } } }

    { media { id ... on Movie { id } } }
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { media { id ... on Movie { id } __typename } }

    query($v: Boolean!) { media { ... on Media @skip(if: $v) { id } } }
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { ... on Book @skip(if: $v) { id } __typename } } }
      vars
        $v

    { media { ... on Book { isbn } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { isbn __typename } } }
    ");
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
    insta::assert_snapshot!(plans.join("\n"), @r"
    { media { title } }
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { media { ... on Book { __typename id } } }

    [1] b   after [0]
      merge
        media.@
      in
        ... on Book { __typename id }
      out
        ... on Book { title }

    { media { title ... on Book { isbn } } }
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { media { ... on Book { isbn __typename id } } }

    [1] b   after [0]
      merge
        media.@
      in
        ... on Book { __typename id }
      out
        ... on Book { title }

    { media { id ... on Book { isbn } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { id isbn __typename } } }
    ");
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
    insta::assert_snapshot!(plans.join("\n"), @r"
    { media { ... on Book { pages } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Readable { ... on Book { pages } __typename } } }

    { media { ... on Readable { pages } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Readable { pages __typename } } }

    { media { ... on Book { pages } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Readable { ... on Book { pages } __typename } } }
    ");
    Ok(())
}

/// a returns `[Book]`, b `[Media]`, so `media` holds `Book`s only and `... on Movie` is left
/// out. `id`, a field of the interface, is read in a with `isbn`, whichever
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
    insta::assert_snapshot!(plans.join("\n"), @r"
    { media { id ... on Book { isbn } ... on Movie { title } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { id isbn __typename } } }

    { media { id ... on Book { pages } ... on Movie { title } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Readable { id ... on Book { pages } __typename } } }
    ");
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
    insta::assert_snapshot!(plans.join("\n"), @r"
    query($v: Boolean!) { media { ... on Media @skip(if: $v) { id } ... on Book { isbn } } }
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { ... on Book @skip(if: $v) { id } isbn __typename } } }
      vars
        $v

    query($v: Boolean!) { media { ... on Media @include(if: $v) { id } ... on Book { isbn } } }
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { ... on Book @include(if: $v) { id } isbn __typename } } }
      vars
        $v

    query($v: Boolean!) { media { ... on Media @include(if: $v) { id } ... on Book { pages } } }
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          media {
            ... on Readable {
              ... on Book { ... on Book @include(if: $v) { id } }
              ... on Book { pages }
              __typename
            }
          }
        }
      vars
        $v
    ");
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
    insta::assert_snapshot!(plans.join("\n"), @r"
    query($v: Boolean!) { media { ... on Media @include(if: $v) { id } } }
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          media {
            ... on Readable {
              ... on Book { ... on Book @include(if: $v) { id } }
              ... on Magazine { ... on Magazine @include(if: $v) { id } }
              __typename
            }
          }
        }
      vars
        $v

    query($v: Boolean!) { media { ... on Media @skip(if: $v) { id ... on Magazine { pages } } } }
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          media {
            ... on Readable {
              ... on Book { ... on Book @skip(if: $v) { id } }
              ... on Magazine { ... on Magazine @skip(if: $v) { id pages } }
              __typename
            }
          }
        }
      vars
        $v
    ");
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
    insta::assert_snapshot!(plans.join("\n"), @r"
    query($v: Boolean!) { media { title ... on Book @include(if: $v) { aOnly @include(if: false) } } }
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { title ... on Book @include(if: $v) { __typename } __typename } } }
      vars
        $v
    ");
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
    insta::assert_snapshot!(plans.join("\n"), @r"
    query($v: Boolean!) { media { ... on Book @include(if: $v) { aOnly @include(if: false) } } }
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { ... on Book @include(if: $v) { __typename } __typename } } }
      vars
        $v
    ");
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
    insta::assert_snapshot!(plans.join("\n"), @r"
    query($v: Boolean!) { media { ... on Media @include(if: $v) { id } ... on Book { isbn } } }
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { ... on Book @include(if: $v) { id } isbn __typename } } }
      vars
        $v

    query($v: Boolean!) { media { ... on Media @skip(if: $v) { id ... on Book { isbn } } } }
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { ... on Book @skip(if: $v) { id isbn } __typename } } }
      vars
        $v

    query($v: Boolean!) { media { ... on Media @skip(if: $v) { id ... on Book { pages } } } }
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          media {
            ... on Readable { ... on Book { ... on Book @skip(if: $v) { id pages } } __typename }
          }
        }
      vars
        $v

    query($v: Boolean!, $w: Boolean!) { media { id ... on Media @skip(if: $v) { __typename ... on Book @include(if: $w) { pages } } } }
    variables
      $v: Boolean!, $w: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          media {
            ... on Readable {
              id
              ... on Book {
                ... on Book @skip(if: $v) { __typename ... on Book @include(if: $w) { pages } }
              }
              __typename
            }
          }
        }
      vars
        $v, $w
    ");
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
    insta::assert_snapshot!(plans.join("\n"), @r"
    # narrowed-no-interface-keyless
    query($a: Boolean!, $b: Boolean!) { media { ... on Media @skip(if: $a) { __typename ... on Media @skip(if: $b) { id } } } }
    variables
      $a: Boolean!, $b: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          media {
            ... on Book {
              ... on Book @skip(if: $a) { __typename ... on Book @skip(if: $b) { id } }
              __typename
            }
          }
        }
      vars
        $a, $b

    query($a: Boolean!, $b: Boolean!) { media { ...F @skip(if: $a) } } fragment F on Media { __typename ... on Media @skip(if: $b) { id } }
    variables
      $a: Boolean!, $b: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          media {
            ... on Book {
              ... on Book @skip(if: $a) { __typename ... on Book @skip(if: $b) { id } }
              __typename
            }
          }
        }
      vars
        $a, $b

    query($a: Boolean!, $b: Boolean!) { media { ... on Media @skip(if: $a) { ... on Book { isbn } ... on Media @skip(if: $b) { id } } } }
    variables
      $a: Boolean!, $b: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          media {
            ... on Book {
              ... on Book @skip(if: $a) { isbn ... on Book @skip(if: $b) { id } }
              __typename
            }
          }
        }
      vars
        $a, $b

    # narrowed-no-interface-keyed
    query($a: Boolean!, $b: Boolean!) { media { ... on Media @skip(if: $a) { __typename ... on Media @skip(if: $b) { id } } } }
    variables
      $a: Boolean!, $b: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          media {
            ... on Book {
              ... on Book @skip(if: $a) { __typename ... on Book @skip(if: $b) { id } }
              __typename
            }
          }
        }
      vars
        $a, $b

    query($a: Boolean!, $b: Boolean!) { media { ...F @skip(if: $a) } } fragment F on Media { __typename ... on Media @skip(if: $b) { id } }
    variables
      $a: Boolean!, $b: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          media {
            ... on Book {
              ... on Book @skip(if: $a) { __typename ... on Book @skip(if: $b) { id } }
              __typename
            }
          }
        }
      vars
        $a, $b

    query($a: Boolean!, $b: Boolean!) { media { ... on Media @skip(if: $a) { ... on Book { isbn } ... on Media @skip(if: $b) { id } } } }
    variables
      $a: Boolean!, $b: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          media {
            ... on Book {
              ... on Book @skip(if: $a) { isbn ... on Book @skip(if: $b) { id } }
              __typename
            }
          }
        }
      vars
        $a, $b

    # narrowed-sub-no-outer
    query($a: Boolean!, $b: Boolean!) { media { ... on Media @skip(if: $a) { __typename ... on Media @skip(if: $b) { id } } } }
    variables
      $a: Boolean!, $b: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          media {
            ... on Readable {
              ... on Book { ... on Book @skip(if: $a) { __typename ... on Book @skip(if: $b) { id } } }
              __typename
            }
          }
        }
      vars
        $a, $b

    query($a: Boolean!, $b: Boolean!) { media { ...F @skip(if: $a) } } fragment F on Media { __typename ... on Media @skip(if: $b) { id } }
    variables
      $a: Boolean!, $b: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          media {
            ... on Readable {
              ... on Book @skip(if: $a) { __typename ... on Book @skip(if: $b) { id } }
              __typename
            }
          }
        }
      vars
        $a, $b

    query($a: Boolean!, $b: Boolean!) { media { ... on Media @skip(if: $a) { ... on Book { pages } ... on Media @skip(if: $b) { id } } } }
    variables
      $a: Boolean!, $b: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          media {
            ... on Readable {
              ... on Book { ... on Book @skip(if: $a) { pages ... on Book @skip(if: $b) { id } } }
              __typename
            }
          }
        }
      vars
        $a, $b
    ");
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
    insta::assert_snapshot!(plans.join("\n"), @r"
    # narrowed-no-interface-keyed
    { media { __typename id } x: media { __typename id } }
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { media { ..._s2 } x: media { ..._s2 } }
        fragment _s2 on Media { __typename id }

    { media { id ... on Book { isbn } } x: media { id ... on Book { isbn } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ..._s9 } x: media { ..._s9 } }
        fragment _s9 on Book { id isbn __typename }

    # narrowed-no-interface-keyless
    { media { __typename id } x: media { __typename id } }
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { media { ..._s2 } x: media { ..._s2 } }
        fragment _s2 on Media { __typename id }

    { media { id ... on Book { isbn } } x: media { id ... on Book { isbn } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ..._s9 } x: media { ..._s9 } }
        fragment _s9 on Book { id isbn __typename }

    # narrowed-sub-no-outer
    { media { __typename id } x: media { __typename id } }
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { media { ..._s2 } x: media { ..._s2 } }
        fragment _s2 on Media { __typename id }

    { media { id ... on Book { pages } } x: media { id ... on Book { pages } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ..._s9 } x: media { ..._s9 } }
        fragment _s9 on Readable { id ... on Book { pages } __typename }
    ");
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
        "{ aShelf { media { title } } }",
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
    insta::assert_snapshot!(plans.join("\n"), @r"
    # narrowed-unreachable-resolver
    { wideShelf { media { ... on Movie { title } } } }
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { wideShelf { media { ... on Movie { title } __typename } } }

    { wideShelf { media { __typename ... on Book { title } ... on Movie { title } } } }
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { wideShelf { media { __typename title } } }

    { aShelf { media { ... on Book { title } ... on Movie { title } } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { aShelf { media { ... on Book { title __typename } } } }

    { aShelf { media { title } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { aShelf { media { ... on Book { title __typename } } } }

    # narrowed-unusable-key
    { wideShelf { media { ... on Movie { title } } } }
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { wideShelf { media { ... on Movie { title } __typename } } }

    { wideShelf { media { __typename ... on Book { title } ... on Movie { title } } } }
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { wideShelf { media { __typename title } } }

    { aShelf { media { ... on Book { title } ... on Movie { title } } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { aShelf { media { ... on Book { title __typename } } } }

    { aShelf { media { title } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { aShelf { media { ... on Book { title __typename } } } }
    ");
    Ok(())
}

/// `Cat.name` and `Dog.nick` share the key `x`. `animals` is fetched again from `c` for both, and
/// can't have both in one selection: that's an error, not a panic
#[test]
fn fields_that_cant_merge_in_a_parent_fetched_again_are_an_error() {
    let supergraph = read_supergraph("fixture/tests/provides-on-interface.supergraph.graphql")
        .replace(
            "  age: Int @join__field(graph: C)",
            "  age: Int @join__field(graph: C)\n  nick: String @join__field(graph: C)",
        );
    let plan = |query: &str| {
        build_query_plan_from_sdl(
            &supergraph,
            parse_operation(query),
            Default::default(),
            Default::default(),
        )
        .unwrap()
        .to_string()
    };
    let issue = "fields that can't merge in one entity selection at Book.animals";
    for query in [
        "{ book { animals { ... on Cat { x: name } ... on Dog { x: nick } } } }",
        "{ book { animals { ... on Cat { nick: name } ... on Dog { nick } } } }",
        "{ book { ... @defer { id } animals { ... on Cat { x: name } ... on Dog { x: nick } } } }",
        "{ book { animals { ... on Cat { x: name } ... @defer { ... on Dog { x: nick } } } } }",
    ] {
        let plan = plan(query);
        assert!(plan.contains(issue), "{query}\n{plan}");
    }
    let plan = plan("{ book { animals { ... on Cat { x: name } ... on Dog { y: nick } } } }");
    assert!(!plan.contains(issue), "{plan}");
}

/// a narrows `media` to `[Book]`, and its `Media` has no `title`: `Book`'s goes under `... on
/// Book`, not under the `... on Media` it's written in. `id` can stay there
#[test]
fn fragment_on_an_interface_without_the_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let plans = narrowed_plans(
        "interface-field-narrowed-provides",
        &[
            "{ media { ... on Media { title } } }",
            "{ media { ...F } } fragment F on Media { title }",
            "{ media { ... on Media { id } } }",
            "{ media { id ... on Media @defer { title } } }",
            "{ media { ... on Media { ... @defer { title } } } }",
        ],
    )?;
    insta::assert_snapshot!(plans.join("\n"), @r"
    { media { ... on Media { title } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { title __typename } } }

    { media { ...F } } fragment F on Media { title }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { title __typename } } }

    { media { ... on Media { id } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { ... on Media { id } __typename } } }

    { media { id ... on Media @defer { title } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { id title __typename } } }

    { media { ... on Media { ... @defer { title } } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { title __typename } } }
    ");
    // `Similar` has no `id`: the key for the deferred part goes under `... on Book` there, however
    // deep the `@defer` is
    let key = |fragment: &str| {
        build_query_plan_with_defaults(
            "fixture/tests/abstract-types.supergraph.graphql",
            parse_operation(&format!(
                "{{ products {{ ... on Book {{ {fragment} }} }} }}"
            )),
        )
        .map(|plan| plan.to_string())
    };
    let deferred = key("... on Similar @defer { similar { hidden } }")?;
    let nested = key("... on Similar { ... @defer { similar { hidden } } }")?;
    assert_eq!(deferred, nested);
    insta::assert_snapshot!(deferred, @r"
    fetches
      fetch               after
      [0] products        -
      [1] products        [0]

    [0] products
      out
        {
          products {
            ... on Book { ... on Similar { __typename ... on Book { __typename id } } }
            __typename
          }
        }

    [1] products   after [0]
      defer
        [0] at products.@
      merge
        products.@
      in
        ... on Book { __typename id }
      out
        ... on Book { similar { hidden } }
    ");
    Ok(())
}

/// `Cat`s of `Big`'s pets and of any box's: `friend` is the same field in both places and goes in
/// one fetch, and so does `name` below it. That one is for every box then, not for `Big`s only
#[test]
fn field_below_one_type_and_then_below_all() -> Result<(), Box<dyn Error>> {
    init_logger();
    let friend = "friend { ... on Cat { name } }";
    for query in [
        format!("{{ boxes {{ ... on Big {{ pet {{ {friend} }} }} pet {{ ... on Pet {{ {friend} }} }} }} }}"),
        format!("{{ boxes {{ ... on Big {{ pet {{ {friend} }} }} ... on Small {{ pet {{ ... on Pet {{ {friend} }} }} }} }} }}"),
        format!("{{ boxes {{ ... on Big {{ pet {{ {friend} }} }} pet {{ ... on Pet @defer {{ {friend} }} }} }} }}"),
        format!("{{ boxes {{ ... on Big {{ pet {{ {friend} }} }} ... on Small @defer {{ pet {{ {friend} }} }} }} }}"),
        // the second `Big` copy adds nothing, and `Small`'s is written like it
        format!("{{ boxes {{ ... on Big {{ pet {{ friend {{ __typename }} {friend} }} }} ... on Big {{ pet {{ {friend} }} }} ... on Small {{ pet {{ {friend} }} }} }} }}"),
    ] {
        let plan = build_query_plan_with_defaults(
            "fixture/tests/narrowed-then-wide.supergraph.graphql",
            parse_operation(&query),
        )?;
        let plan = format!("{plan}");
        let (_, names) = plan.split_once("[2] c   after [1]").expect(&plan);
        insta::allow_duplicates! {
            insta::assert_snapshot!(names, @r"
            merge
              boxes.@.pet.friend
            in
              ... on Cat { __typename id }
            out
              ... on Cat { name }
            ");
        }
    }
    Ok(())
}
