use crate::query_planner::{
    tests::testkit::{build_query_plan_with_defaults, init_logger},
    utils::parsing::parse_operation,
};
use std::error::Error;

#[test]
fn override_with_requires_many() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          userInA {
            id
            name
            aName
            cName
          }
          userInB {
            id
            name
            aName
            cName
          }
          userInC {
            id
            name
            aName
            cName
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/override_requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               -
      [2] c               -
      [3] b               [0], [2]
      [4] a               [0], [1], [2], [3]
      [5] c               [0], [1], [2], [3]

    [0] a
      out
        { userInA { id __typename } }

    [1] b
      out
        { userInB { id name __typename } }

    [2] c
      out
        { userInC { id __typename } }

    [3] b   after [0], [2]
      merge
        userInA
        userInC
      in
        ... on User { __typename id }
      out
        ... on User { name }

    [4] a   after [0], [1], [2], [3]
      merge
        userInA
        userInB
        userInC
      in
        ... on User { __typename id name }
      out
        ... on User { aName }

    [5] c   after [0], [1], [2], [3]
      merge
        userInA
        userInB
        userInC
      in
        ... on User { __typename id name }
      out
        ... on User { cName }
    ");

    Ok(())
}

#[test]
fn override_with_requires_cname_in_c() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          userInC {
            cName
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/override_requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] c               -
      [1] b               [0]
      [2] c               [0], [1]

    [0] c
      out
        { userInC { __typename id } }

    [1] b   after [0]
      merge
        userInC
      in
        ... on User { __typename id }
      out
        ... on User { name }

    [2] c   after [0], [1]
      merge
        userInC
      in
        ... on User { __typename id name }
      out
        ... on User { cName }
    ");

    Ok(())
}

#[test]
fn override_with_requires_cname_in_a() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          userInA {
            cName
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/override_requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] c               [0], [1]

    [0] a
      out
        { userInA { __typename id } }

    [1] b   after [0]
      merge
        userInA
      in
        ... on User { __typename id }
      out
        ... on User { name }

    [2] c   after [0], [1]
      merge
        userInA
      in
        ... on User { __typename id name }
      out
        ... on User { cName }
    ");

    Ok(())
}

#[test]
fn override_with_requires_aname_in_a() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          userInA {
            aName
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/override_requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] a               [0], [1]

    [0] a
      out
        { userInA { __typename id } }

    [1] b   after [0]
      merge
        userInA
      in
        ... on User { __typename id }
      out
        ... on User { name }

    [2] a   after [0], [1]
      merge
        userInA
      in
        ... on User { __typename id name }
      out
        ... on User { aName }
    ");

    Ok(())
}
