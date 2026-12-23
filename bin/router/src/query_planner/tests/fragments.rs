use crate::query_planner::{
    tests::testkit::{build_query_plan_with_defaults, init_logger},
    utils::parsing::parse_operation,
};
use std::error::Error;

/// Regression test: multiple inline fragments on the same concrete type inside an abstract type
/// fragment should all be evaluated, not just the first one.
/// Uses `account(id:)` (concrete parent type `Account`) with a `... on Node` abstract fragment
/// to force the `expand_abstract_fragment` path, where two `... on Account` inline fragments
/// must both be collected and merged so all their fields appear in the query plan.
#[test]
fn multiple_inline_fragments_on_same_concrete_type_within_interface_fragment(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          account(id: "a1") {
            ... on Node {
              ... on Account {
                id
              }
              ... on Account {
                username
              }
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

    [0] a
      out
        { account(id: "a1") { ... on Node { ... on Account { id } ... on Account { username } } } }
    "#);

    Ok(())
}

/// Regression test: when an abstract-type fragment carries a directive (e.g. `@include`)
/// and a nested concrete-type fragment carries another `@include` with a *different*
/// argument, both conditions must be preserved in the query plan. Because `@include`/
/// `@skip` are non-repeatable, the parent directive must be carried by an outer wrapper
/// fragment around the inner one.
#[test]
fn nested_same_name_directives_on_abstract_and_concrete_fragments() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($parent: Boolean!, $child: Boolean!) {
          account(id: "a1") {
            ... on Node @include(if: $parent) {
              ... on Account @include(if: $child) {
                username
              }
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
    variables
      $parent: Boolean!, $child: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          account(id: "a1") {
            ... on Node @include(if: $parent) { ... on Account @include(if: $child) { username } }
          }
        }
      vars
        $parent, $child
    "#);

    Ok(())
}

/// When the parent abstract fragment and the nested concrete fragment carry the
/// *same* directive with the *same* argument, the duplicate must be collapsed —
/// no redundant nesting should appear in the plan.
#[test]
fn nested_same_directive_same_arg_on_abstract_and_concrete_fragments() -> Result<(), Box<dyn Error>>
{
    init_logger();
    let document = parse_operation(
        r#"
        query ($cond: Boolean!) {
          account(id: "a1") {
            ... on Node @include(if: $cond) {
              ... on Account @include(if: $cond) {
                username
              }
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
    variables
      $cond: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          account(id: "a1") {
            ... on Node @include(if: $cond) { ... on Account @include(if: $cond) { username } }
          }
        }
      vars
        $cond
    "#);

    Ok(())
}

/// When the parent abstract fragment carries `@skip` and the nested concrete fragment
/// carries `@include`, both directives must be preserved (different names, so they can
/// be merged onto the same fragment).
#[test]
fn nested_different_directives_on_abstract_and_concrete_fragments() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($skip: Boolean!, $include: Boolean!) {
          account(id: "a1") {
            ... on Node @skip(if: $skip) {
              ... on Account @include(if: $include) {
                username
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/corrupted-supergraph-node-id.supergraph.graphql",
        document,
    )?;

    let plan_str = format!("{}", query_plan);
    assert!(
        plan_str.contains("$skip"),
        "parent @skip directive must be preserved: {plan_str}"
    );
    assert!(
        plan_str.contains("$include"),
        "child @include directive must be preserved: {plan_str}"
    );

    insta::assert_snapshot!(plan_str, @r#"
    variables
      $skip: Boolean!, $include: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          account(id: "a1") {
            ... on Node @skip(if: $skip) { ... on Account @include(if: $include) { username } }
          }
        }
      vars
        $skip, $include
    "#);

    Ok(())
}

/// When the parent abstract fragment carries `@include` and the nested concrete fragment
/// has *no* directive, the parent's `@include` must be merged onto the concrete fragment.
#[test]
fn parent_directive_only_on_abstract_fragment() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($parent: Boolean!) {
          account(id: "a1") {
            ... on Node @include(if: $parent) {
              ... on Account {
                username
              }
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
    variables
      $parent: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { account(id: "a1") { ... on Node @include(if: $parent) { ... on Account { username } } } }
      vars
        $parent
    "#);

    Ok(())
}

/// Reusing the same named fragment with different `@include` conditions on the same
/// concrete parent must preserve both conditions as separate wrappers.
#[test]
fn reusable_fragment_with_mixed_include_conditions_on_concrete_parent() -> Result<(), Box<dyn Error>>
{
    init_logger();
    let document = parse_operation(
        r#"
        query ($first: Boolean!, $second: Boolean!) {
          account(id: "a1") {
            ...AccountFields @include(if: $first)
            ...AccountFields @include(if: $second)
          }
        }

        fragment AccountFields on Account {
          username
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/corrupted-supergraph-node-id.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    variables
      $first: Boolean!, $second: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          account(id: "a1") {
            ...AccountFields @include(if: $first)
            ...AccountFields @include(if: $second)
          }
        }
        fragment AccountFields on Account { username }
      vars
        $first, $second
    "#);

    Ok(())
}

/// Reusing the same named fragment with different `@include` conditions under an
/// abstract parent must keep both conditions through type expansion.
#[test]
fn reusable_fragment_with_mixed_include_conditions_on_abstract_parent() -> Result<(), Box<dyn Error>>
{
    init_logger();
    let document = parse_operation(
        r#"
        query ($first: Boolean!, $second: Boolean!) {
          account(id: "a1") {
            ... on Node {
              ...AccountFields @include(if: $first)
              ...AccountFields @include(if: $second)
            }
          }
        }

        fragment AccountFields on Account {
          username
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/corrupted-supergraph-node-id.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    variables
      $first: Boolean!, $second: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          account(id: "a1") {
            ... on Node { ...AccountFields @include(if: $first) ...AccountFields @include(if: $second) }
          }
        }
        fragment AccountFields on Account { username }
      vars
        $first, $second
    "#);

    Ok(())
}

#[test]
fn simple_inline_fragment() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
            query {
              products {
                price {
                  amount
                  currency
                }
                ... on Product {
                  isAvailable
                }
              }
            }"#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/testing.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] store           -
      [1] info            [0]
      [2] cost            [0], [1]

    [0] store
      out
        { products { __typename id } }

    [1] info   after [0]
      merge
        products
      in
        ... on Product { __typename id }
      out
        ... on Product { isAvailable uuid }

    [2] cost   after [0], [1]
      merge
        products
      in
        ... on Product { __typename uuid }
      out
        ... on Product { price { amount currency } }
    ");

    Ok(())
}

#[test]
fn fragment_spread() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        fragment ProductInfo on Product {
          isAvailable
        }

        query {
          products {
            price {
              amount
              currency
            }
            ...ProductInfo
          }
        }"#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/testing.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] store           -
      [1] info            [0]
      [2] cost            [0], [1]

    [0] store
      out
        { products { __typename id } }

    [1] info   after [0]
      merge
        products
      in
        ... on Product { __typename id }
      out
        ... on Product { isAvailable uuid }

    [2] cost   after [0], [1]
      merge
        products
      in
        ... on Product { __typename uuid }
      out
        ... on Product { price { amount currency } }
    ");

    Ok(())
}

/// A fragment is written once for the two places it's used, but nothing in it is this subgraph's:
/// its only field is behind another fragment. `fragment F1 on Cat {}` isn't valid GraphQL
#[test]
fn a_shared_fragment_with_nothing_left_in_it_is_left_out() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query { book { animals { ...F1 ...F2 } animals { ...F1 } } }
        fragment F0 on Cat { id }
        fragment F1 on Cat { ...F0 }
        fragment F2 on Dog { id }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/provides-typename-interface.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] c               [0]

    [0] a
      out
        { book { animals { __typename } __typename id } }

    [1] c   after [0]
      merge
        book
      in
        ... on Book { __typename id }
      out
        ... on Book { ..._u22 animals { __typename ... on Dog { id } } }
        fragment _u22 on Book { animals { __typename ... on Cat { id } } }
    ");

    Ok(())
}

/// Every wrapper around it is left out too, and what's next to it stays
#[test]
fn nested_fragments_with_nothing_left_in_them_are_left_out() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query($a: Boolean!) {
          book { animals { ...F1 ...F3 } animals { ...F1 ...F2 @include(if: $a) ...F3 } }
        }
        fragment F0 on Cat { id }
        fragment F1 on Cat { ... on Cat { ...F0 } ... @include(if: $a) { ...F0 } }
        fragment F2 on Animal { ...F1 }
        fragment F3 on Cat { __typename ...F0 }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/provides-typename-interface.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $a: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] c               [0]

    [0] a
      out
        { book { animals { ...F3 __typename } __typename id } }
        fragment F3 on Cat { __typename }

    [1] c   after [0]
      merge
        book
      in
        ... on Book { __typename id }
      out
        ... on Book {
          ..._u31
          ..._u39
          animals {
            __typename
            ... on Cat { ... on Cat @include(if: $a) { ... on Cat @include(if: $a) { ..._u35 } } }
          }
        }
        fragment _u31 on Book { animals { __typename ... on Cat { ..._u35 } } }
        fragment _u39 on Book {
          animals { __typename ... on Cat { ... on Cat @include(if: $a) { ..._u35 } } }
        }
        fragment _u35 on Cat { id }
      vars
        $a
    ");

    Ok(())
}
