use crate::query_planner::{
    tests::testkit::{build_query_plan_with_defaults, init_logger},
    utils::parsing::parse_operation,
};
use std::error::Error;

#[test]
pub fn mutation_referencing_query() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation {
          doSomething {
            ok
            query {
              healthCheck
              user(id: 1) {
                name
              }
            }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/root-reentry.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] two             -
      [1] one             [0]

    [0] two
      out
        { doSomething { ok query { healthCheck } } }
      mutation

    [1] one   after [0]
      merge
        doSomething.query
      out
        { user(id: 1) { name } }
    ");

    Ok(())
}

#[test]
pub fn mutation_referencing_query_with_alias() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation {
          doSomething {
            ok
            info: query {
              healthCheck
              user(id: 1) {
                name
              }
            }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/root-reentry.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] two             -
      [1] one             [0]

    [0] two
      out
        { doSomething { ok info: query { healthCheck } } }
      mutation

    [1] one   after [0]
      merge
        doSomething.info
      out
        { user(id: 1) { name } }
    ");

    Ok(())
}

#[test]
pub fn mutation_referencing_query_with_condition() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation($withQuery: Boolean!) {
          doSomething {
            ok
            query @include(if: $withQuery) {
              healthCheck
              user(id: 1) {
                name
              }
            }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/root-reentry.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $withQuery: Boolean!

    fetches
      fetch               after
      [0] two             -
      [1] one             [0]

    [0] two
      out
        { doSomething { ok query @include(if: $withQuery) { healthCheck } } }
      vars
        $withQuery
      mutation

    [1] one   after [0]
      merge
        doSomething.query
      out
        { user(id: 1) { name } }
    ");

    Ok(())
}

#[test]
pub fn query_referencing_query() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          healthCheck
          user(id: 1) {
            name
          }
          system {
            healthCheck
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/root-reentry.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] one             -
      [1] two             -

    [0] one
      out
        { user(id: 1) { name } }

    [1] two
      out
        { healthCheck system { healthCheck } }
    ");

    Ok(())
}

#[test]
pub fn query_referencing_query_cross_subgraphs() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          healthCheck
          user(id: 1) {
            name
          }
          system {
            healthCheck
            user(id: 1) {
              name
            }
            system {
              healthCheck
              user(id: 1) {
                name
              }
              system {
                healthCheck
              }
            }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/root-reentry.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] one             -
      [1] two             -
      [2] one             [1]
      [3] one             [1]

    [0] one
      out
        { user(id: 1) { name } }

    [1] two
      out
        { healthCheck system { healthCheck system { healthCheck system { healthCheck } } } }

    [2] one   after [1]
      merge
        system
      out
        { user(id: 1) { name } }

    [3] one   after [1]
      merge
        system.system
      out
        { user(id: 1) { name } }
    ");

    Ok(())
}

#[test]
pub fn query_referncing_through_inner() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          user(id: 1) {
            id
            name
          }
          inner {
            toQuery {
              user(id: 1) {
                id
                name
              }
            }
            toMutation {
              doSomething {
                ok
                query {
                  healthCheck
                  user(id: 1) {
                    name
                  }
                }
              }
            }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/root-reentry.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] one             -
      [1] two             -
      [2] one             [1]
      [3] one             [1]

    [0] one
      out
        { user(id: 1) { id name } }

    [1] two
      out
        { inner { toQuery { __typename } toMutation { doSomething { ok query { healthCheck } } } } }

    [2] one   after [1]
      merge
        inner.toQuery
      out
        { user(id: 1) { id name } }

    [3] one   after [1]
      merge
        inner.toMutation.doSomething.query
      out
        { user(id: 1) { name } }
    ");

    Ok(())
}

// Start with a mutation to subgraph "two", then all re-entry fields are resolved from "one"
#[test]
pub fn mutation_then_full_reentry_jump() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
      mutation {
        doSomething { # two
          query { # jump to one
            user(id: 1) { # one
              name # one
            }
          }
        }
      }
      "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/root-reentry.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] two             -
      [1] one             [0]

    [0] two
      out
        { doSomething { query { __typename } } }
      mutation

    [1] one   after [0]
      merge
        doSomething.query
      out
        { user(id: 1) { name } }
    ");

    Ok(())
}

// Start with a mutation to subgraph "two", then all mixed fetch from both subgraphs
#[test]
pub fn mutation_then_mixed_query() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
      mutation {
        doSomething { # two
          ok # two
          query { # one+two
            healthCheck # two
            user(id: 1) { # one
              name # one
            }
          }
        }
      }
      "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/root-reentry.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] two             -
      [1] one             [0]

    [0] two
      out
        { doSomething { ok query { healthCheck } } }
      mutation

    [1] one   after [0]
      merge
        doSomething.query
      out
        { user(id: 1) { name } }
    ");

    Ok(())
}
