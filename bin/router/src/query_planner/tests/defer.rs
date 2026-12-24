//! `@defer` plans, see `ast::defer`. A fetch with `defer: N` is for the deferred part `N`, it
//! runs once the fetches it reads from are done. The rest are for the primary part.

use std::error::Error;

use crate::query_planner::tests::testkit::{
    build_defer_display_plan, build_query_plan_with_defaults, init_logger,
};
use crate::query_planner::utils::parsing::parse_operation;

const FIXTURE: &str = "fixture/products-example.supergraph.graphql";

#[test]
fn deferred_fields_from_another_subgraph_get_their_own_fetch() -> Result<(), Box<dyn Error>> {
    init_logger();
    let plan = build_query_plan_with_defaults(
        FIXTURE,
        parse_operation(
            r#"
            {
              topProducts {
                upc
                name
                ... @defer {
                  reviews { body }
                }
              }
            }
            "#,
        ),
    )?;
    insta::assert_snapshot!(format!("{}", plan), @r"
    fetches
      fetch               after
      [0] products        -
      [1] reviews         [0]

    [0] products
      out
        { topProducts { upc name __typename } }

    [1] reviews   after [0]
      defer
        [0] at topProducts.@
      merge
        topProducts.@
      in
        ... on Product { __typename upc }
      out
        ... on Product { reviews { body } }
    ");
    Ok(())
}

#[test]
fn deferred_fields_from_the_same_subgraph_get_their_own_entity_call() -> Result<(), Box<dyn Error>>
{
    init_logger();
    let plan = build_query_plan_with_defaults(
        FIXTURE,
        parse_operation(
            r#"
            {
              topProducts {
                upc
                ... @defer { name }
              }
            }
            "#,
        ),
    )?;
    insta::assert_snapshot!(format!("{}", plan), @r"
    fetches
      fetch               after
      [0] products        -
      [1] products        [0]

    [0] products
      out
        { topProducts { upc __typename } }

    [1] products   after [0]
      defer
        [0] at topProducts.@
      merge
        topProducts.@
      in
        ... on Product { __typename upc }
      out
        ... on Product { name }
    ");
    Ok(())
}

#[test]
fn nested_defers_get_their_own_calls() -> Result<(), Box<dyn Error>> {
    init_logger();
    let plan = build_query_plan_with_defaults(
        FIXTURE,
        parse_operation(
            r#"
            {
              topProducts {
                upc
                ... @defer(label: "reviews") {
                  reviews {
                    body
                    author {
                      id
                      ... @defer(label: "author") { name }
                    }
                  }
                }
              }
            }
            "#,
        ),
    )?;
    insta::assert_snapshot!(format!("{}", plan), @r"
    fetches
      fetch               after
      [0] products        -
      [1] reviews         [0]
      [2] accounts        [1]

    [0] products
      out
        { topProducts { upc __typename } }

    [1] reviews   after [0]
      defer
        [0] at topProducts.@
      merge
        topProducts.@
      in
        ... on Product { __typename upc }
      out
        ... on Product { reviews { body author { id __typename } } }

    [2] accounts   after [1]
      defer
        [1] at topProducts.@.reviews.@.author
      merge
        topProducts.@.reviews.@.author
      in
        ... on User { __typename id }
      out
        ... on User { name }
    ");
    Ok(())
}

#[test]
fn deferred_root_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let plan = build_query_plan_with_defaults(
        FIXTURE,
        parse_operation(
            r#"
            {
              topProducts { upc }
              ... @defer { me { id name } }
            }
            "#,
        ),
    )?;
    insta::assert_snapshot!(format!("{}", plan), @r"
    fetches
      fetch               after
      [0] accounts        -
      [1] products        -

    [0] accounts
      defer
        [0] at (root)
      out
        { me { id name } }

    [1] products
      out
        { topProducts { upc } }
    ");
    Ok(())
}

#[test]
fn conditional_fragment_at_the_root_has_no_type_condition() -> Result<(), Box<dyn Error>> {
    init_logger();
    let plan = build_query_plan_with_defaults(
        FIXTURE,
        parse_operation(
            r#"
            query ($x: Boolean!) {
              me { id }
              ... @include(if: $x) { me { name } }
            }
            "#,
        ),
    )?;
    // a subgraph can name its root type something else, so the fragment has no `on Query`
    let text = plan.to_string();
    assert!(text.contains("@include(if: $x)"), "{text}");
    Ok(())
}

#[test]
fn defer_beside_another_directive_is_deferred() -> Result<(), Box<dyn Error>> {
    init_logger();
    let plan = build_query_plan_with_defaults(
        FIXTURE,
        parse_operation(
            r#"
            query {
              topProducts {
                upc
                ... @defer @custom {
                  reviews { body }
                }
              }
            }
            "#,
        ),
    )?;
    insta::assert_snapshot!(format!("{}", plan), @r"
    fetches
      fetch               after
      [0] products        -
      [1] reviews         [0]

    [0] products
      out
        { topProducts { upc __typename } }

    [1] reviews   after [0]
      defer
        [0] at topProducts.@
      merge
        topProducts.@
      in
        ... on Product { __typename upc }
      out
        ... on Product { reviews { body } }
    ");
    Ok(())
}

#[test]
fn defer_with_include_keeps_the_include() -> Result<(), Box<dyn Error>> {
    init_logger();
    let plan = build_query_plan_with_defaults(
        FIXTURE,
        parse_operation(
            r#"
            query ($i: Boolean!) {
              topProducts {
                upc
                ... @include(if: $i) @defer {
                  reviews { body }
                }
              }
            }
            "#,
        ),
    )?;
    insta::assert_snapshot!(format!("{}", plan), @r"
    variables
      $i: Boolean!

    fetches
      fetch               after
      [0] products        -
      [1] reviews         [0]

    [0] products
      out
        { topProducts { upc __typename } }

    [1] reviews   after [0]
      defer
        [0] at topProducts.@
      merge
        topProducts.@
      in
        ... on Product { __typename upc }
      out
        ... on Product { ... on Product @include(if: $i) { reviews { body } } }
      vars
        $i
    ");
    Ok(())
}

/// How plans with `@defer` look when exposed: `Defer`, `Primary` and `Deferred`.
#[test]
fn display_plans() -> Result<(), Box<dyn Error>> {
    init_logger();
    let show = |query: &str| -> Result<String, Box<dyn Error>> {
        let plan = build_defer_display_plan(FIXTURE, parse_operation(query))?;
        Ok(plan.to_string())
    };

    insta::assert_snapshot!(show(
        r#"{ topProducts { upc ... @defer(label: "reviews") { reviews { body } } } }"#
    )?, @r"
    fetches
      fetch               after
      [0] products        -
      [1] reviews         [0]

    [0] products
      out
        { topProducts { upc __typename } }

    [1] reviews   after [0]
      defer
        [0] at topProducts.@
      merge
        topProducts.@
      in
        ... on Product { __typename upc }
      out
        ... on Product { reviews { body } }
    ");
    insta::assert_snapshot!(show(
        r#"{ topProducts { upc ... @defer(label: "reviews") { reviews { body author { id ... @defer(label: "author") { name } } } } } }"#
    )?, @r"
    fetches
      fetch               after
      [0] products        -
      [1] reviews         [0]
      [2] accounts        [1]

    [0] products
      out
        { topProducts { upc __typename } }

    [1] reviews   after [0]
      defer
        [0] at topProducts.@
      merge
        topProducts.@
      in
        ... on Product { __typename upc }
      out
        ... on Product { reviews { body author { id __typename } } }

    [2] accounts   after [1]
      defer
        [1] at topProducts.@.reviews.@.author
      merge
        topProducts.@.reviews.@.author
      in
        ... on User { __typename id }
      out
        ... on User { name }
    ");
    Ok(())
}

#[test]
fn deferred_fields_under_include_get_their_own_entity_call() -> Result<(), Box<dyn Error>> {
    init_logger();
    let plan = build_query_plan_with_defaults(
        FIXTURE,
        parse_operation(
            r#"
            query ($i: Boolean!) {
              topProducts {
                upc
                ... @include(if: $i) @defer {
                  name
                }
              }
            }
            "#,
        ),
    )?;
    insta::assert_snapshot!(format!("{}", plan), @r"
    variables
      $i: Boolean!

    fetches
      fetch               after
      [0] products        -
      [1] products        [0]

    [0] products
      out
        { topProducts { upc __typename } }

    [1] products   after [0]
      defer
        [0] at topProducts.@
      merge
        topProducts.@
      in
        ... on Product { __typename upc }
      out
        ... on Product { ... on Product @include(if: $i) { name } }
      vars
        $i
    ");
    Ok(())
}

/// An entity call under a deferred one, with an `@include` of its own, still waits for the
/// `@defer`: it reads what the deferred call fetched.
#[test]
fn nested_condition_keeps_the_defer_of_the_call_it_reads_from() -> Result<(), Box<dyn Error>> {
    init_logger();
    let plan = |query: &str| -> Result<String, Box<dyn Error>> {
        Ok(build_query_plan_with_defaults(FIXTURE, parse_operation(query))?.to_string())
    };
    insta::assert_snapshot!(plan(
        r#"query ($v: Boolean!) { me { id } ... @defer { me { reviews @include(if: $v) { body } } } }"#
    )?, @r"
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] accounts        -
      [1] reviews         [0]

    [0] accounts
      out
        { me { id __typename } }

    [1] reviews   after [0]
      defer
        [0] at (root)
      merge
        me
      in
        ... on User { __typename id }
      out
        ... on User { reviews @include(if: $v) { body } }
      vars
        $v
    ");
    insta::assert_snapshot!(plan(
        r#"query ($v: Boolean!) { topProducts { upc ... @defer { reviews { author @include(if: $v) { name } } } } }"#
    )?, @r"
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] products        -
      [1] reviews         [0]
      [2] accounts        [1]

    [0] products
      out
        { topProducts { upc __typename } }

    [1] reviews   after [0]
      defer
        [0] at topProducts.@
      merge
        topProducts.@
      in
        ... on Product { __typename upc }
      out
        ... on Product { reviews { author @include(if: $v) { __typename id } } }
      vars
        $v

    [2] accounts   after [1]
      defer
        [0] at topProducts.@
      merge
        topProducts.@.reviews.@.author
      in
        ... on User { __typename id }
      out
        ... on User { name }
    ");
    Ok(())
}

/// The same field twice, once under an `@include`, with a `@defer` only in the conditional one:
/// the deferred call keeps both conditions.
#[test]
fn deferred_call_under_a_conditional_copy_of_a_field_keeps_its_conditions(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let plan = build_query_plan_with_defaults(
        FIXTURE,
        parse_operation(
            r#"query ($v: Boolean!) {
              me {
                reviews { id author { birthday } }
                reviews @include(if: $v) { ... @defer { author { username } } }
              }
            }"#,
        ),
    )?;
    insta::assert_snapshot!(format!("{}", plan), @r"
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] accounts        -
      [1] reviews         [0]
      [2] accounts        [1]

    [0] accounts
      out
        { me { __typename id } }

    [1] reviews   after [0]
      merge
        me
      in
        ... on User { __typename id }
      out
        ... on User {
          reviews { id author { __typename id } }
          reviews @include(if: $v) { author { username } }
        }
      vars
        $v

    [2] accounts   after [1]
      merge
        me.reviews.@.author
      in
        ... on User { __typename id }
      out
        ... on User { birthday }
    ");
    Ok(())
}

#[test]
fn deferred_calls_under_a_skipped_copy_and_a_plain_copy_of_a_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let plan = build_query_plan_with_defaults(
        FIXTURE,
        parse_operation(
            r#"query ($v: Boolean!) {
              user(id: "2") {
                reviews @skip(if: $v) { ... @defer { author { birthday } } }
                reviews { author { id } ... @defer { body } }
              }
            }"#,
        ),
    )?;
    insta::assert_snapshot!(format!("{}", plan), @r#"
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] accounts        -
      [1] reviews         [0]
      [2] accounts        [1]
      [3] reviews         [1]

    [0] accounts
      out
        { user(id: "2") { __typename id } }

    [1] reviews   after [0]
      merge
        user
      in
        ... on User { __typename id }
      out
        ... on User {
          reviews @skip(if: $v) { author { __typename id } }
          reviews { author { id } __typename id }
        }
      vars
        $v

    [2] accounts   after [1]
      defer
        [0] at user.reviews.@.author
      merge
        user.reviews.@.author
      in
        ... on User { __typename id }
      out
        ... on User { ... on User @skip(if: $v) { birthday } }
      vars
        $v

    [3] reviews   after [1]
      defer
        [1] at user.reviews.@
      merge
        user.reviews.@
      in
        ... on Review { __typename id }
      out
        ... on Review { body }
    "#);
    Ok(())
}

/// Entity calls to one subgraph that run at the same time are batched into one request, but
/// only within a part. Here both `reviews` calls are in the same deferred part, so they're one
/// batch for that part.
#[test]
fn entity_calls_of_one_deferred_part_are_batched() -> Result<(), Box<dyn Error>> {
    init_logger();
    let plan = build_query_plan_with_defaults(
        FIXTURE,
        parse_operation(
            r#"
            {
              topProducts { upc }
              me { id }
              ... @defer {
                topProducts { reviews { body } }
                me { reviews { body } }
              }
            }
            "#,
        ),
    )?;
    insta::assert_snapshot!(format!("{}", plan), @r"
    fetches
      fetch               after
      [0] accounts        -
      [1] products        -
      [2] reviews         [0], [1]

    [0] accounts
      out
        { me { id __typename } }

    [1] products
      out
        { topProducts { upc __typename } }

    [2] reviews   after [0], [1]
      defer
        [0] at (root)
      alias _e0
        merge
          topProducts.@
        in
          ... on Product { __typename upc }
        out
          ... on Product { reviews { ..._s14 } }
      alias _e1
        merge
          me
        in
          ... on User { __typename id }
        out
          ... on User { reviews { ..._s14 } }
      fragments
        fragment _s14 on Review { body }
    ");
    Ok(())
}

/// The same two `reviews` calls, each in its own deferred part. A batch can't span parts, a
/// part has to be able to go out without waiting for the other, so they stay two calls.
#[test]
fn entity_calls_of_different_deferred_parts_are_not_batched() -> Result<(), Box<dyn Error>> {
    init_logger();
    let plan = build_query_plan_with_defaults(
        FIXTURE,
        parse_operation(
            r#"
            {
              topProducts { upc ... @defer { reviews { body } } }
              me { id ... @defer { reviews { body } } }
            }
            "#,
        ),
    )?;
    insta::assert_snapshot!(format!("{}", plan), @r"
    fetches
      fetch               after
      [0] accounts        -
      [1] products        -
      [2] reviews         [1]
      [3] reviews         [0]

    [0] accounts
      out
        { me { id __typename } }

    [1] products
      out
        { topProducts { upc __typename } }

    [2] reviews   after [1]
      defer
        [0] at topProducts.@
      merge
        topProducts.@
      in
        ... on Product { __typename upc }
      out
        ... on Product { reviews { body } }

    [3] reviews   after [0]
      defer
        [1] at me
      merge
        me
      in
        ... on User { __typename id }
      out
        ... on User { reviews { body } }
    ");
    Ok(())
}

/// `Node`'s `box` is a `Box`, `Car`'s is a `Big`, and only `Big` has a `name`. The deferred
/// `name` goes into the `box` of `Node` the first part has, under `... on Big`: `Box` doesn't
/// have the field, the subgraph would reject the whole request. `kind` is on both, it needs no
/// condition
#[test]
fn deferred_field_goes_in_a_wider_copy_under_its_type() -> Result<(), Box<dyn Error>> {
    let plan = |q| {
        build_query_plan_with_defaults(
            "fixture/tests/defer-narrower-copy.supergraph.graphql",
            parse_operation(q),
        )
    };
    let name = plan("{ node { box { kind } ... on Car @defer { box { name } } } }")?;
    insta::assert_snapshot!(format!("{name}"), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { node { box { kind __typename ... on Big { name } } ... on Car { __typename id } __typename } }
    ");
    let kind = plan("{ node { box { __typename } ... on Car @defer { box { kind } } } }")?;
    insta::assert_snapshot!(format!("{kind}"), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { node { box { __typename kind } ... on Car { __typename id } __typename } }
    ");
    Ok(())
}

/// `cost` needs the `height` of a `Bed`'s `box`, from another subgraph. The first part gets it for
/// a `Cat`'s bed only, so the deferred `cost` of a `Dog`'s bed can't come from the first part's
/// request, though both are at `any.@.bed`. `size` needs nothing from elsewhere: it can
#[test]
fn deferred_requires_next_to_another_types() -> Result<(), Box<dyn Error>> {
    let plan = |q: &str| {
        build_query_plan_with_defaults(
            "fixture/tests/defer-requires-other-type.supergraph.graphql",
            parse_operation(q),
        )
    };
    let cost = plan(
        "{ any { ... on Cat { bed { cost } } ... on Dog { bed { __typename ... @defer { cost } } } } }",
    )?;
    insta::assert_snapshot!(format!("{cost}"), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] c               [1]
      [3] c               [1]
      [4] b               [1], [2]
      [5] b               [1], [3]

    [0] a
      out
        { any { ... on Cat { __typename id } ... on Dog { __typename id } __typename } }

    [1] b   after [0]
      merge
        any.@
      in
        ... on Cat { __typename id } ... on Dog { __typename id }
      out
        ... on Cat { bed { __typename id box { width __typename code } } }
        ... on Dog { bed { __typename id box { width __typename code } } }

    [2] c   after [1]
      defer
        [0] at any.@.bed
      merge
        any.@.bed.box
      in
        ... on Box { __typename code }
      out
        ... on Box { height }

    [3] c   after [1]
      merge
        any.@.bed.box
      in
        ... on Box { __typename code }
      out
        ... on Box { height }

    [4] b   after [1], [2]
      defer
        [0] at any.@.bed
      merge
        any.@.bed
      in
        ... on Bed { __typename id box { width height } }
      out
        ... on Bed { cost }

    [5] b   after [1], [3]
      merge
        any.@.bed
      in
        ... on Bed { __typename id box { width height } }
      out
        ... on Bed { cost }
    ");
    // the same with fields below it
    let price = plan(
        "{ any { ... on Cat { bed { price { amount } } } ... on Dog { bed { __typename ... @defer { price { amount } } } } } }",
    )?;
    let price = format!("{price}").replace("price { amount }", "cost");
    assert_eq!(price, format!("{cost}"));
    let size = plan(
        "{ any { ... on Cat { bed { size } } ... on Dog { bed { __typename ... @defer { size } } } } }",
    )?;
    insta::assert_snapshot!(format!("{size}"), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] b               [1]

    [0] a
      out
        { any { ... on Cat { __typename id } ... on Dog { __typename id } __typename } }

    [1] b   after [0]
      merge
        any.@
      in
        ... on Cat { __typename id } ... on Dog { __typename id }
      out
        ... on Cat { bed { __typename id box { width } } }
        ... on Dog { bed { __typename id box { width } } }

    [2] b   after [1]
      merge
        any.@.bed
      in
        ... on Bed { __typename id box { width } }
      out
        ... on Bed { size }
    ");
    Ok(())
}
