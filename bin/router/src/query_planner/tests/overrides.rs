use crate::query_planner::{
    tests::testkit::PlannerOverrideContext,
    tests::testkit::{build_query_plan, build_query_plan_with_defaults, init_logger},
    utils::parsing::parse_operation,
};
use std::error::Error;

#[test]
fn single_simple_overrides() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          feed {
            createdAt
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple_overrides.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { feed { createdAt } }
    ");

    Ok(())
}

// `feed` comes from either subgraph: it goes where `bFeed` has to, one request
#[test]
fn shared_root_field_joins_the_one_it_must() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          feed {
            id
          }
          bFeed {
            id
            createdAt
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple_overrides.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { feed { id } bFeed { id createdAt } }
    ");

    Ok(())
}

#[test]
fn two_fields_simple_overrides() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          aFeed {
            createdAt
          }
          bFeed {
            createdAt
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple_overrides.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               -
      [2] b               [0]

    [0] a
      out
        { aFeed { __typename id } }

    [1] b
      out
        { bFeed { createdAt } }

    [2] b   after [0]
      merge
        aFeed.@
      in
        ... on Post { __typename id }
      out
        ... on Post { createdAt }
    ");

    Ok(())
}

#[test]
fn override_object_field_but_interface_is_requested() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          feed {
            id
            createdAt
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/override-type-interface.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { feed { id __typename ... on ImagePost { __typename id } } }

    [1] b   after [0]
      merge
        feed.@
      in
        ... on ImagePost { __typename id }
      out
        ... on ImagePost { createdAt }
    ");
    Ok(())
}

#[test]
fn progressive_override_percentage_test() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          aFeed {
            createdAt
          }
          bFeed {
            createdAt
          }
        }
        "#,
    );
    let query_plan = build_query_plan(
        "fixture/tests/simple-progressive-overrides.supergraph.graphql",
        document.clone(),
        // @override(label: "percentage(75)")
        PlannerOverrideContext::from_percentage(50.0),
        Default::default(),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               -
      [2] b               [0]

    [0] a
      out
        { aFeed { __typename id } }

    [1] b
      out
        { bFeed { createdAt } }

    [2] b   after [0]
      merge
        aFeed.@
      in
        ... on Post { __typename id }
      out
        ... on Post { createdAt }
    ");

    let query_plan = build_query_plan(
        "fixture/tests/simple-progressive-overrides.supergraph.graphql",
        document,
        // @override(label: "percentage(75)")
        PlannerOverrideContext::from_percentage(90.0),
        Default::default(),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               -
      [2] a               [1]

    [0] a
      out
        { aFeed { createdAt } }

    [1] b
      out
        { bFeed { __typename id } }

    [2] a   after [1]
      merge
        bFeed.@
      in
        ... on Post { __typename id }
      out
        ... on Post { createdAt }
    ");
    Ok(())
}

#[test]
fn progressive_override_flag_test() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          feed {
            id
          }
        }
        "#,
    );
    let query_plan = build_query_plan(
        "fixture/tests/simple-progressive-overrides.supergraph.graphql",
        document.clone(),
        // @override(label: "feed_in_b")
        PlannerOverrideContext::from_flag("feed_in_b".into()),
        Default::default(),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { feed { id } }
    ");

    let query_plan = build_query_plan(
        "fixture/tests/simple-progressive-overrides.supergraph.graphql",
        document,
        // @override(label: "feed_in_b")
        PlannerOverrideContext::from_flag("different_flag".into()),
        Default::default(),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { feed { id } }
    ");
    Ok(())
}

/// `b` takes `User.media`, a union field, from `a` behind a label. Each union member has its own
/// edge, and the label has to be on all of them, or `b` keeps serving `media` with the flag off.
#[test]
fn progressive_override_of_union_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          me {
            media {
              ... on Book {
                id
              }
              ... on Movie {
                id
              }
            }
          }
        }
        "#,
    );

    // flag on: `media` comes from b
    let query_plan = build_query_plan(
        "fixture/tests/union-progressive-override.supergraph.graphql",
        document.clone(),
        PlannerOverrideContext::from_flag("media_in_b".into()),
        Default::default(),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { me { media { ... on Book { id } ... on Movie { id } __typename } } }
    ");

    // flag off: a still owns `media`
    let query_plan = build_query_plan(
        "fixture/tests/union-progressive-override.supergraph.graphql",
        document,
        PlannerOverrideContext::from_flag("different_flag".into()),
        Default::default(),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -
      [1] a               [0]

    [0] b
      out
        { me { __typename id } }

    [1] a   after [0]
      merge
        me
      in
        ... on User { __typename id }
      out
        ... on User { media { ... on Book { id } ... on Movie { id } __typename } }
    ");

    Ok(())
}

/// `b` takes `User.orders` from `a` behind a label, and provides `sku` on it. The provided `sku`
/// only counts when `orders` really comes from `b`.
#[test]
fn progressive_override_of_provides_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          me {
            orders {
              sku
            }
          }
        }
        "#,
    );
    // flag on: `orders` comes from b, and so does the provided `sku`
    let query_plan = build_query_plan(
        "fixture/tests/provides-progressive-override.supergraph.graphql",
        document.clone(),
        PlannerOverrideContext::from_flag("orders_in_b".into()),
        Default::default(),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { me { orders { sku } } }
    ");

    // flag off: a still owns `orders`, so b's @provides path can't be used
    let query_plan = build_query_plan(
        "fixture/tests/provides-progressive-override.supergraph.graphql",
        document,
        PlannerOverrideContext::from_flag("different_flag".into()),
        Default::default(),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -
      [1] a               [0]

    [0] b
      out
        { me { __typename id } }

    [1] a   after [0]
      merge
        me
      in
        ... on User { __typename id }
      out
        ... on User { orders { sku } }
    ");

    Ok(())
}

/// Same as above, with a union field. `b` takes `User.media` from `a` behind a label and
/// provides `title` on both members. Each member has its own edge, and the label has to be on
/// all of them.
#[test]
fn progressive_override_of_provides_union_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          me {
            media {
              ... on Book {
                title
              }
              ... on Movie {
                title
              }
            }
          }
        }
        "#,
    );

    // flag on: `media` comes from b, and so do the provided titles
    let query_plan = build_query_plan(
        "fixture/tests/provides-union-progressive-override.supergraph.graphql",
        document.clone(),
        PlannerOverrideContext::from_flag("media_in_b".into()),
        Default::default(),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { me { media { ... on Book { title } ... on Movie { title } __typename } } }
    ");

    // flag off: a still owns `media`
    let query_plan = build_query_plan(
        "fixture/tests/provides-union-progressive-override.supergraph.graphql",
        document,
        PlannerOverrideContext::from_flag("different_flag".into()),
        Default::default(),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -
      [1] a               [0]

    [0] b
      out
        { me { __typename id } }

    [1] a   after [0]
      merge
        me
      in
        ... on User { __typename id }
      out
        ... on User { media { ... on Book { title } ... on Movie { title } __typename } }
    ");

    Ok(())
}

const OVERRIDDEN_MEMBER_FIELD: &str =
    "fixture/tests/interface-object-requires-overridden-member-field.supergraph.graphql";
const PROGRESSIVELY_OVERRIDDEN_MEMBER_FIELD: &str =
    "fixture/tests/interface-object-requires-progressively-overridden-member-field.supergraph.graphql";

/// `Account.title` is in `first`, but `Admin.title` moved to `third` with `@override`. Reading the
/// interface's field reads it for an `Admin` from `third`.
#[test]
fn override_of_interface_member_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ accounts { title } }");
    let query_plan = build_query_plan_with_defaults(OVERRIDDEN_MEMBER_FIELD, document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] first           -
      [1] third           [0]

    [0] first
      out
        { accounts { ... on Moderator { title } __typename ... on Admin { __typename id } } }

    [1] third   after [0]
      merge
        accounts.@
      in
        ... on Admin { __typename id }
      out
        ... on Admin { title }
    ");

    Ok(())
}

/// The same with `@override(label: "percent(50)")`: `third` for a request in the 50%, `first` for
/// the rest.
#[test]
fn progressive_override_of_interface_member_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ accounts { title } }");

    let in_range = build_query_plan(
        PROGRESSIVELY_OVERRIDDEN_MEMBER_FIELD,
        document.clone(),
        PlannerOverrideContext::from_percentage(0.0),
        Default::default(),
    )?;
    insta::assert_snapshot!(format!("{}", in_range), @r"
    fetches
      fetch               after
      [0] first           -
      [1] third           [0]

    [0] first
      out
        { accounts { ... on Moderator { title } __typename ... on Admin { __typename id } } }

    [1] third   after [0]
      merge
        accounts.@
      in
        ... on Admin { __typename id }
      out
        ... on Admin { title }
    ");

    let out_of_range = build_query_plan(
        PROGRESSIVELY_OVERRIDDEN_MEMBER_FIELD,
        document,
        PlannerOverrideContext::from_percentage(90.0),
        Default::default(),
    )?;
    insta::assert_snapshot!(format!("{}", out_of_range), @r"
    fetches
      fetch               after
      [0] first           -

    [0] first
      out
        { accounts { title __typename } }
    ");

    Ok(())
}

/// Asking for the field on the type itself, under its interface, follows the override too.
#[test]
fn progressive_override_of_interface_member_field_in_fragment() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ accounts { ... on Admin { title } } }");
    let query_plan = build_query_plan(
        PROGRESSIVELY_OVERRIDDEN_MEMBER_FIELD,
        document,
        PlannerOverrideContext::from_percentage(0.0),
        Default::default(),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] first           -
      [1] third           [0]

    [0] first
      out
        { accounts { ... on Admin { __typename id } __typename } }

    [1] third   after [0]
      merge
        accounts.@
      in
        ... on Admin { __typename id }
      out
        ... on Admin { title }
    ");

    Ok(())
}

/// `Admin.scope: Query` moved from `first` to `third`, and `version` is only in `fourth`. Going
/// back to `Query` through `scope` starts from `third`, not from `first` that no longer has it.
#[test]
fn override_of_field_that_reenters_root() -> Result<(), Box<dyn Error>> {
    init_logger();
    let fixture = "fixture/tests/override-root-reentry.supergraph.graphql";

    let query_plan = build_query_plan_with_defaults(
        fixture,
        parse_operation("{ admin { scope { version } } }"),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] first           -
      [1] third           [0]
      [2] fourth          [1]

    [0] first
      out
        { admin { __typename id } }

    [1] third   after [0]
      merge
        admin
      in
        ... on Admin { __typename id }
      out
        ... on Admin { scope { __typename } }

    [2] fourth   after [1]
      merge
        admin.scope
      out
        { version }
    ");

    // through the interface, only the Admins' `scope` moved
    let query_plan = build_query_plan_with_defaults(
        fixture,
        parse_operation("{ accounts { scope { version } } }"),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] first           -
      [1] fourth          [0]
      [2] third           [0]
      [3] fourth          [2]

    [0] first
      out
        {
          accounts {
            ... on Moderator { scope { __typename } }
            __typename
            ... on Admin { __typename id }
          }
        }

    [1] fourth   after [0]
      merge
        accounts.@.scope
      out
        { version }

    [2] third   after [0]
      merge
        accounts.@
      in
        ... on Admin { __typename id }
      out
        ... on Admin { scope { __typename } }

    [3] fourth   after [2]
      merge
        accounts.@.scope
      out
        { version }
    ");

    // back to the root through `scope` twice, and to a field `third` has itself
    let query_plan = build_query_plan_with_defaults(
        fixture,
        parse_operation("{ admin { scope { admin { scope { ping } } } } }"),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] first           -
      [1] third           [0]
      [2] first           [1]
      [3] third           [2]

    [0] first
      out
        { admin { __typename id } }

    [1] third   after [0]
      merge
        admin
      in
        ... on Admin { __typename id }
      out
        ... on Admin { scope { __typename } }

    [2] first   after [1]
      merge
        admin.scope
      out
        { admin { __typename id } }

    [3] third   after [2]
      merge
        admin.scope.admin
      in
        ... on Admin { __typename id }
      out
        ... on Admin { scope { ping } }
    ");
    let query_plan =
        build_query_plan_with_defaults(fixture, parse_operation("{ admin { scope { ping } } }"))?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] first           -
      [1] third           [0]

    [0] first
      out
        { admin { __typename id } }

    [1] third   after [0]
      merge
        admin
      in
        ... on Admin { __typename id }
      out
        ... on Admin { scope { ping } }
    ");

    Ok(())
}

/// The same with `@override(label: "percent(50)")`: `third` for a request in the 50%, `first` for
/// the rest.
#[test]
fn progressive_override_of_field_that_reenters_root() -> Result<(), Box<dyn Error>> {
    init_logger();
    let fixture = "fixture/tests/progressive-override-root-reentry.supergraph.graphql";
    let document = parse_operation("{ admin { scope { version } } }");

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
      [2] fourth          [1]

    [0] first
      out
        { admin { __typename id } }

    [1] third   after [0]
      merge
        admin
      in
        ... on Admin { __typename id }
      out
        ... on Admin { scope { __typename } }

    [2] fourth   after [1]
      merge
        admin.scope
      out
        { version }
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
        { admin { scope { __typename } } }

    [1] fourth   after [0]
      merge
        admin.scope
      out
        { version }
    ");

    // through the interface, only the Admins' `scope` moved, for a request in the 50%
    let query_plan = build_query_plan(
        fixture,
        parse_operation("{ accounts { scope { version } } }"),
        PlannerOverrideContext::from_percentage(0.0),
        Default::default(),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] first           -
      [1] fourth          [0]
      [2] third           [0]
      [3] fourth          [2]

    [0] first
      out
        {
          accounts {
            ... on Moderator { scope { __typename } }
            __typename
            ... on Admin { __typename id }
          }
        }

    [1] fourth   after [0]
      merge
        accounts.@.scope
      out
        { version }

    [2] third   after [0]
      merge
        accounts.@
      in
        ... on Admin { __typename id }
      out
        ... on Admin { scope { __typename } }

    [3] fourth   after [2]
      merge
        accounts.@.scope
      out
        { version }
    ");

    Ok(())
}

// a supergraph with a field set or graph we can't use is refused at load, not served broken
#[test]
fn broken_supergraph_is_refused() {
    let sdl = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/fixture/tests/simple_overrides.supergraph.graphql"
    ))
    .unwrap();
    let load = |text: String| {
        crate::query_planner::planner::schema::load(Box::leak(text.into_boxed_str())).map(|_| ())
    };
    assert!(load(sdl.clone()).is_ok());
    let key = r#"@join__type(graph: A, key: "id")"#;
    assert!(sdl.contains(key));
    // a key field the type doesn't have
    assert!(load(sdl.replace(key, r#"@join__type(graph: A, key: "nope")"#)).is_err());
    // a field set that doesn't parse
    assert!(load(sdl.replace(key, r#"@join__type(graph: A, key: "id }")"#)).is_err());
    // a graph that doesn't say where it is
    let graph = r#"B @join__graph(name: "b", url: "")"#;
    assert!(sdl.contains(graph));
    assert!(load(sdl.replace(graph, "B")).is_err());
}
