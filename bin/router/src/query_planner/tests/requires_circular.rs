use crate::query_planner::{
    tests::testkit::{build_query_plan_with_defaults, init_logger},
    utils::parsing::parse_operation,
};
use std::error::Error;

#[test]
fn requires_circular_1() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          feed {
            byNovice
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-circular.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] a               [1]
      [3] b               [0], [1], [2]

    [0] a
      out
        { feed { __typename id } }

    [1] b   after [0]
      merge
        feed.@
      in
        ... on Post { __typename id }
      out
        ... on Post { author { __typename id } }

    [2] a   after [1]
      merge
        feed.@.author
      in
        ... on Author { __typename id }
      out
        ... on Author { yearsOfExperience }

    [3] b   after [0], [1], [2]
      merge
        feed.@
      in
        ... on Post { __typename id author { yearsOfExperience } }
      out
        ... on Post { byNovice }
    ");

    Ok(())
}

#[test]
fn requires_circular_2() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          feed {
            byExpert
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-circular.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] a               [1]
      [3] b               [0], [1], [2]
      [4] a               [0], [3]

    [0] a
      out
        { feed { __typename id } }

    [1] b   after [0]
      merge
        feed.@
      in
        ... on Post { __typename id }
      out
        ... on Post { author { __typename id } }

    [2] a   after [1]
      merge
        feed.@.author
      in
        ... on Author { __typename id }
      out
        ... on Author { yearsOfExperience }

    [3] b   after [0], [1], [2]
      merge
        feed.@
      in
        ... on Post { __typename id author { yearsOfExperience } }
      out
        ... on Post { byNovice }

    [4] a   after [0], [3]
      merge
        feed.@
      in
        ... on Post { __typename id byNovice }
      out
        ... on Post { byExpert }
    ");

    Ok(())
}
