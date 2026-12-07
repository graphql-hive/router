use crate::query_planner::{
    tests::testkit::{build_query_plan_with_defaults, init_logger},
    utils::parsing::parse_operation,
};
use std::error::Error;

/// Promoted from generated seed 4. Overlapping `@requires` chains selected through repeated
/// product fields and fragments must survive fetch-step merges without stale step references.
#[test]
fn overlapping_requires_chains_survive_fetch_step_merges() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(include_str!("fixtures/overlapping_requires_chains.graphql"));
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires_requires.supergraph.graphql",
        document,
    )?;
    insta::assert_snapshot!(format!("{query_plan}"), @r"
    fetches
      fetch               after
      [0] b               -
      [1] a               [0]
      [2] c               [0], [1]
      [3] d               [0], [2]

    [0] b
      out
        { product { ..._s2 ..._s2 __typename id hasDiscount } }
        fragment _s2 on Product { __typename id hasDiscount }

    [1] a   after [0]
      merge
        product
      in
        ... on Product { __typename id }
      out
        ... on Product { price }

    [2] c   after [0], [1]
      merge
        product
      in
        ... on Product { __typename id hasDiscount price }
      out
        ... on Product { isExpensiveWithDiscount isExpensive }

    [3] d   after [0], [2]
      merge
        product
      in
        ... on Product { __typename id isExpensiveWithDiscount isExpensive isExpensive }
      out
        ... on Product {
          requestedA: canAffordWithAndWithoutDiscount
          canAffordWithAndWithoutDiscount
          requestedB: canAffordWithAndWithoutDiscount
          canAfford
        }
    ");

    Ok(())
}

#[test]
fn one() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          product {
            canAffordWithDiscount
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires_requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -
      [1] c               [0]
      [2] d               [0], [1]

    [0] b
      out
        { product { __typename id hasDiscount } }

    [1] c   after [0]
      merge
        product
      in
        ... on Product { __typename id hasDiscount }
      out
        ... on Product { isExpensiveWithDiscount }

    [2] d   after [0], [1]
      merge
        product
      in
        ... on Product { __typename id isExpensiveWithDiscount }
      out
        ... on Product { canAffordWithDiscount }
    ");

    Ok(())
}

#[test]
fn one_with_one_local() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          product {
            fieldInD
            canAffordWithDiscount
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires_requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -
      [1] c               [0]
      [2] d               [0], [1]

    [0] b
      out
        { product { __typename id hasDiscount } }

    [1] c   after [0]
      merge
        product
      in
        ... on Product { __typename id hasDiscount }
      out
        ... on Product { isExpensiveWithDiscount }

    [2] d   after [0], [1]
      alias _e0
        merge
          product
        in
          ... on Product { __typename id }
        out
          ... on Product { fieldInD }
      alias _e1
        merge
          product
        in
          ... on Product { __typename id isExpensiveWithDiscount }
        out
          ... on Product { canAffordWithDiscount }
    ");

    Ok(())
}

#[test]
fn two_fields_with_the_same_requirements() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          product {
            canAffordWithDiscount
            canAffordWithDiscount2
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires_requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -
      [1] c               [0]
      [2] d               [0], [1]

    [0] b
      out
        { product { __typename id hasDiscount } }

    [1] c   after [0]
      merge
        product
      in
        ... on Product { __typename id hasDiscount }
      out
        ... on Product { isExpensiveWithDiscount }

    [2] d   after [0], [1]
      merge
        product
      in
        ... on Product { __typename id isExpensiveWithDiscount isExpensiveWithDiscount }
      out
        ... on Product { canAffordWithDiscount canAffordWithDiscount2 }
    ");

    Ok(())
}

#[test]
fn one_more() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          product {
            canAfford
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires_requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -
      [1] a               [0]
      [2] c               [0], [1]
      [3] d               [0], [2]

    [0] b
      out
        { product { __typename id } }

    [1] a   after [0]
      merge
        product
      in
        ... on Product { __typename id }
      out
        ... on Product { price }

    [2] c   after [0], [1]
      merge
        product
      in
        ... on Product { __typename id price }
      out
        ... on Product { isExpensive }

    [3] d   after [0], [2]
      merge
        product
      in
        ... on Product { __typename id isExpensive }
      out
        ... on Product { canAfford }
    ");

    Ok(())
}

#[test]
fn another_two_fields_with_the_same_requirements() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          product {
            canAfford
            canAfford2
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires_requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -
      [1] a               [0]
      [2] c               [0], [1]
      [3] d               [0], [2]

    [0] b
      out
        { product { __typename id } }

    [1] a   after [0]
      merge
        product
      in
        ... on Product { __typename id }
      out
        ... on Product { price }

    [2] c   after [0], [1]
      merge
        product
      in
        ... on Product { __typename id price }
      out
        ... on Product { isExpensive }

    [3] d   after [0], [2]
      merge
        product
      in
        ... on Product { __typename id isExpensive isExpensive }
      out
        ... on Product { canAfford canAfford2 }
    ");

    Ok(())
}

#[test]
fn two_fields() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          product {
            canAffordWithDiscount
            canAfford
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires_requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -
      [1] a               [0]
      [2] c               [0], [1]
      [3] d               [0], [2]

    [0] b
      out
        { product { __typename id hasDiscount } }

    [1] a   after [0]
      merge
        product
      in
        ... on Product { __typename id }
      out
        ... on Product { price }

    [2] c   after [0], [1]
      merge
        product
      in
        ... on Product { __typename id hasDiscount price }
      out
        ... on Product { isExpensiveWithDiscount isExpensive }

    [3] d   after [0], [2]
      merge
        product
      in
        ... on Product { __typename id isExpensiveWithDiscount isExpensive }
      out
        ... on Product { canAffordWithDiscount canAfford }
    ");

    Ok(())
}

#[test]
fn two_fields_same_requirement_different_order() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          product {
            canAffordWithAndWithoutDiscount
            canAffordWithAndWithoutDiscount2
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires_requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -
      [1] a               [0]
      [2] c               [0], [1]
      [3] d               [0], [2]

    [0] b
      out
        { product { __typename id hasDiscount } }

    [1] a   after [0]
      merge
        product
      in
        ... on Product { __typename id }
      out
        ... on Product { price }

    [2] c   after [0], [1]
      merge
        product
      in
        ... on Product { __typename id hasDiscount price }
      out
        ... on Product { isExpensiveWithDiscount isExpensive }

    [3] d   after [0], [2]
      merge
        product
      in
        ... on Product {
          __typename
          id
          isExpensiveWithDiscount
          isExpensive
          isExpensive
          isExpensiveWithDiscount
        }
      out
        ... on Product { canAffordWithAndWithoutDiscount canAffordWithAndWithoutDiscount2 }
    ");

    Ok(())
}

#[test]
fn many() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          product {
            id
            price
            hasDiscount
            isExpensive
            isExpensiveWithDiscount
            canAfford
            canAfford2
            canAffordWithDiscount
            canAffordWithDiscount2
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires_requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -
      [1] a               [0]
      [2] c               [0], [1]
      [3] d               [0], [2]

    [0] b
      out
        { product { id hasDiscount __typename } }

    [1] a   after [0]
      merge
        product
      in
        ... on Product { __typename id }
      out
        ... on Product { price }

    [2] c   after [0], [1]
      alias _e0
        merge
          product
        in
          ... on Product { __typename id price hasDiscount }
        out
          ... on Product { isExpensive isExpensiveWithDiscount }
      alias _e1
        merge
          product
        in
          ... on Product { __typename id hasDiscount }
        out
          ... on Product { isExpensiveWithDiscount }

    [3] d   after [0], [2]
      merge
        product
      in
        ... on Product {
          __typename
          id
          isExpensive
          isExpensive
          isExpensiveWithDiscount
          isExpensiveWithDiscount
        }
      out
        ... on Product { canAfford canAfford2 canAffordWithDiscount canAffordWithDiscount2 }
    ");

    Ok(())
}
