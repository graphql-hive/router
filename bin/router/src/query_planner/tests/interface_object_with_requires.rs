use crate::query_planner::{
    tests::testkit::PlannerOverrideContext,
    tests::testkit::{build_query_plan, build_query_plan_with_defaults, init_logger},
    utils::parsing::parse_operation,
};
use std::error::Error;

#[test]
fn interface_object_requiring_interface_fields() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          anotherUsers {
            id
            name
            username
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-object-with-requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -
      [1] a               [0]
      [2] b               [0], [1]

    [0] b
      out
        { anotherUsers { id __typename } }

    [1] a   after [0]
      merge
        anotherUsers.@
      in
        ... on NodeWithName { __typename id }
      out
        ... on NodeWithName { name }

    [2] b   after [0], [1]
      merge
        anotherUsers.@
      in
        ... on NodeWithName { __typename id name }
      out
        ... on NodeWithName { username }
    ");

    Ok(())
}

#[test]
fn interface_field_from_remote_graph_with_requires() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          users {
            id
            name
            username
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-object-with-requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { users { id name __typename } }

    [1] b   after [0]
      merge
        users.@
      in
        ... on NodeWithName { __typename id name }
      out
        ... on NodeWithName { username }
    ");

    Ok(())
}

#[test]
fn inline_fragment_on_interface_object_for_remote_type_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          anotherUsers {
            ... on User {
              age
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-object-with-requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -
      [1] a               [0]

    [0] b
      out
        { anotherUsers { __typename id } }

    [1] a   after [0]
      merge
        anotherUsers.@
      in
        ... on NodeWithName { __typename id }
      out
        ... on NodeWithName { ... on User { age } __typename }
    ");

    Ok(())
}

#[test]
fn inline_fragment_on_local_type_behind_interface() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          users {
            ... on User {
              age
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-object-with-requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { users { ... on User { age } __typename } }
    ");

    Ok(())
}

#[test]
fn interface_object_field_with_requires_and_inline_fragment() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          anotherUsers {
            ... on User {
              age
              id
              name
              username
            }
            id
            name
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-object-with-requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -
      [1] a               [0]
      [2] b               [1]

    [0] b
      out
        { anotherUsers { id __typename } }

    [1] a   after [0]
      merge
        anotherUsers.@
      in
        ... on NodeWithName { __typename id }
      out
        ... on NodeWithName { ... on User { age id name __typename } __typename name }

    [2] b   after [1]
      merge
        anotherUsers.@
      in
        ... on User { __typename id name }
      out
        ... on NodeWithName { username }
    ");

    Ok(())
}

#[test]
fn interface_field_from_remote_graph_with_requires_and_inline_fragment(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          users {
            ... on User {
              age
              id
              name
              username
            }
            id
            name
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-object-with-requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { users { ... on User { age id name __typename } id name __typename } }

    [1] b   after [0]
      merge
        users.@
      in
        ... on User { __typename id name }
      out
        ... on NodeWithName { username }
    ");

    Ok(())
}

/// The same-type fragment keeps its own condition under `... on User`, with `users` being
/// `[NodeWithName]`, an interface object in another subgraph.
#[test]
fn conditional_same_type_fragment_under_a_type_condition() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query($v: Boolean!) {
          users {
            ... on User {
              ... on User @skip(if: $v) {
                id
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-object-with-requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { users { ... on User { ... on User @skip(if: $v) { id } } __typename } }
      vars
        $v
    ");

    Ok(())
}

/// Both conditions stay: `$a` on the typeless fragment, `$b` on `... on User` inside it.
#[test]
fn conditional_type_condition_inside_a_conditional_fragment() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query($a: Boolean!, $b: Boolean!) {
          users {
            ... @skip(if: $a) {
              ... on User @skip(if: $b) {
                id
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-object-with-requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $a: Boolean!, $b: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { users { ... on NodeWithName @skip(if: $a) { ... on User @skip(if: $b) { id } } __typename } }
      vars
        $a, $b
    ");

    Ok(())
}

#[test]
fn interface_object_requires_field_external_in_one_member() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          accounts {
            fullTitle
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-object-requires-external-member-field.supergraph.graphql",
        document,
    )?;

    // `fourth` needs `Account.title`. `first` has the field on the interface, but `Admin.title`
    // is `@external` there, so it can't give it for an `Admin`. That one comes from `third`.
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] first           -
      [1] third           [0]
      [2] fourth          [0], [1]

    [0] first
      out
        { accounts { __typename id ... on Admin { __typename id } ... on Moderator { title } } }

    [1] third   after [0]
      merge
        accounts.@
      in
        ... on Admin { __typename id }
      out
        ... on Admin { title }

    [2] fourth   after [0], [1]
      merge
        accounts.@
      in
        ... on Account { __typename id title }
      out
        ... on Account { fullTitle }
    ");

    Ok(())
}

/// Like `interface_object_requires_field_external_in_one_member`, with `Admin.title` moved from
/// `first` to `third` by `@override`. `first` still has the field on the interface, but not for an
/// `Admin`.
#[test]
fn interface_object_requires_field_overridden_in_one_member() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ accounts { fullTitle } }");
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/interface-object-requires-overridden-member-field.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] first           -
      [1] third           [0]
      [2] fourth          [0], [1]

    [0] first
      out
        { accounts { __typename id ... on Admin { __typename id } ... on Moderator { title } } }

    [1] third   after [0]
      merge
        accounts.@
      in
        ... on Admin { __typename id }
      out
        ... on Admin { title }

    [2] fourth   after [0], [1]
      merge
        accounts.@
      in
        ... on Account { __typename id title }
      out
        ... on Account { fullTitle }
    ");

    Ok(())
}

/// The same with `@override(label: "percent(50)")`: `Admin.title` comes from `third` for a
/// request in the 50%, and from `first` for the rest.
#[test]
fn interface_object_requires_field_progressively_overridden_in_one_member(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let fixture =
        "fixture/tests/interface-object-requires-progressively-overridden-member-field.supergraph.graphql";
    let document = parse_operation("{ accounts { fullTitle } }");

    let in_range = build_query_plan(
        fixture,
        document.clone(),
        PlannerOverrideContext::from_percentage(0.0),
        Default::default(),
    )?;
    insta::assert_snapshot!(format!("{}", in_range), @r"
    fetches
      fetch               after
      [0] first           -
      [1] third           [0]
      [2] fourth          [0], [1]

    [0] first
      out
        { accounts { __typename id ... on Admin { __typename id } ... on Moderator { title } } }

    [1] third   after [0]
      merge
        accounts.@
      in
        ... on Admin { __typename id }
      out
        ... on Admin { title }

    [2] fourth   after [0], [1]
      merge
        accounts.@
      in
        ... on Account { __typename id title }
      out
        ... on Account { fullTitle }
    ");

    let out_of_range = build_query_plan(
        fixture,
        document,
        PlannerOverrideContext::from_percentage(90.0),
        Default::default(),
    )?;
    insta::assert_snapshot!(format!("{}", out_of_range), @r"
    fetches
      fetch               after
      [0] first           -
      [1] fourth          [0]

    [0] first
      out
        { accounts { __typename id title } }

    [1] fourth   after [0]
      merge
        accounts.@
      in
        ... on Account { __typename id title }
      out
        ... on Account { fullTitle }
    ");

    Ok(())
}

/// The same with `@override(label: "beta")`: `Admin.title` comes from `third` when the flag is on,
/// and from `first` when it's off.
#[test]
fn interface_object_requires_field_overridden_by_flag_in_one_member() -> Result<(), Box<dyn Error>>
{
    init_logger();
    let fixture =
        "fixture/tests/interface-object-requires-flag-overridden-member-field.supergraph.graphql";
    let document = parse_operation("{ accounts { fullTitle } }");

    let on = build_query_plan(
        fixture,
        document.clone(),
        PlannerOverrideContext::from_flag("beta".to_string()),
        Default::default(),
    )?;
    insta::assert_snapshot!(format!("{}", on), @r"
    fetches
      fetch               after
      [0] first           -
      [1] third           [0]
      [2] fourth          [0], [1]

    [0] first
      out
        { accounts { __typename id ... on Admin { __typename id } ... on Moderator { title } } }

    [1] third   after [0]
      merge
        accounts.@
      in
        ... on Admin { __typename id }
      out
        ... on Admin { title }

    [2] fourth   after [0], [1]
      merge
        accounts.@
      in
        ... on Account { __typename id title }
      out
        ... on Account { fullTitle }
    ");

    let off = build_query_plan(
        fixture,
        document,
        PlannerOverrideContext::default(),
        Default::default(),
    )?;
    insta::assert_snapshot!(format!("{}", off), @r"
    fetches
      fetch               after
      [0] first           -
      [1] fourth          [0]

    [0] first
      out
        { accounts { __typename id title } }

    [1] fourth   after [0]
      merge
        accounts.@
      in
        ... on Account { __typename id title }
      out
        ... on Account { fullTitle }
    ");

    Ok(())
}

/// Asking for the field next to the one that requires it: `fourth` gets an `Admin`'s from `third`,
/// like the client does.
#[test]
fn interface_object_requires_field_progressively_overridden_and_selected(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ accounts { title fullTitle } }");
    let query_plan = build_query_plan(
        "fixture/tests/interface-object-requires-progressively-overridden-member-field.supergraph.graphql",
        document,
        PlannerOverrideContext::from_percentage(0.0),
        Default::default(),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] first           -
      [1] third           [0]
      [2] fourth          [0], [1]

    [0] first
      out
        { accounts { ... on Moderator { title } __typename ... on Admin { __typename id } id } }

    [1] third   after [0]
      merge
        accounts.@
      in
        ... on Admin { __typename id }
      out
        ... on Admin { title }

    [2] fourth   after [0], [1]
      merge
        accounts.@
      in
        ... on Account { __typename id title }
      out
        ... on Account { fullTitle }
    ");

    Ok(())
}
