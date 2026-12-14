use crate::query_planner::{
    tests::testkit::{build_query_plan_with_defaults, init_logger},
    utils::parsing::parse_operation,
};
use std::error::Error;

#[test]
fn requires_with_fragments_on_interfaces() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          userFromA {
            permissions
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-with-fragments.supergraph.graphql",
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
          userFromA {
            __typename
            id
            profile {
              displayName
              __typename
              ... on Account {
                accountType
                __typename
                ... on AdminAccount { adminLevel }
                ... on GuestAccount { guestToken }
              }
            }
          }
        }

    [1] b   after [0]
      merge
        userFromA
      in
        ... on User {
          __typename
          id
          profile {
            displayName
            __typename
            ... on Account {
              accountType
              __typename
              ... on AdminAccount { adminLevel }
              ... on GuestAccount { guestToken }
            }
          }
        }
      out
        ... on User { permissions }
    ");

    Ok(())
}

#[test]
fn requires_with_union_type_condition() -> Result<(), Box<dyn Error>> {
    init_logger();
    // Media only lives in pricing, so `... on Media` has to keep Book there,
    // otherwise the whole requirement goes away and pricing never gets the title
    let document = parse_operation(
        r#"
        query {
          products {
            price
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-union-type-condition.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] catalog         -
      [1] pricing         [0]

    [0] catalog
      out
        {
          products {
            __typename
            id
            book { __typename ... on Media { __typename ... on Book { title } } }
          }
        }

    [1] pricing   after [0]
      merge
        products.@
      in
        ... on Product {
          __typename
          id
          book { __typename ... on Media { __typename ... on Book { title } } }
        }
      out
        ... on Product { price }
    ");

    Ok(())
}

#[test]
fn requires_root_fragment_on_inapplicable_type() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          products {
            isExpensive
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-inapplicable-root-fragment.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] products        -
      [1] inventory       [0]

    [0] products
      out
        { products { __typename upc price } }

    [1] inventory   after [0]
      merge
        products.@
      in
        ... on Product { __typename upc __typename ... on Product { price } ... on Other { price } }
      out
        ... on Product { isExpensive }
    ");

    Ok(())
}

/// `permissions @skip(if: $skip)` needs more of `profile` than `basicPermissions` does, and the
/// extra part is only fetched when `$skip` is false. In one shared call, `$skip: true` would send
/// a `profile` with fields missing, it'd become `null` and break `basicPermissions`. So they get
/// separate calls.
#[test]
fn conditional_requires_stay_out_of_an_unconditional_call() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($skip: Boolean!) {
          userFromA {
            basicPermissions
            permissions @skip(if: $skip)
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-with-fragments.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $skip: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        {
          userFromA {
            __typename
            id
            profile { __typename displayName }
            ... on User @skip(if: $skip) {
              __typename
              id
              profile {
                displayName
                __typename
                ... on Account {
                  accountType
                  __typename
                  ... on AdminAccount { adminLevel }
                  ... on GuestAccount { guestToken }
                }
              }
            }
          }
        }
      vars
        $skip

    [1] b   after [0]
      merge
        userFromA
      in
        ... on User {
          __typename
          id
          profile { __typename ... on Profile { displayName } }
          profile {
            displayName
            __typename
            ... on Account {
              accountType
              __typename
              ... on AdminAccount { adminLevel }
              ... on GuestAccount { guestToken }
            }
          }
        }
      out
        ... on User { basicPermissions permissions @skip(if: $skip) }
      vars
        $skip
    ");

    Ok(())
}

/// Same as above, plus `permissions` on another `userFromA` under `@include`. Neither
/// conditional call shares with `basicPermissions`, and the two conditional ones stay separate
/// too.
#[test]
fn merged_conditional_requires_stay_out_of_an_unconditional_call() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($skip: Boolean!, $include: Boolean!) {
          userFromA {
            basicPermissions
            permissions @skip(if: $skip)
          }
          userFromA @include(if: $include) {
            permissions
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-with-fragments.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $skip: Boolean!, $include: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        {
          userFromA {
            __typename
            id
            profile { __typename displayName }
            ... on User @skip(if: $skip) {
              __typename
              id
              profile {
                displayName
                __typename
                ... on Account {
                  accountType
                  __typename
                  ... on AdminAccount { adminLevel }
                  ... on GuestAccount { guestToken }
                }
              }
            }
          }
          userFromA @include(if: $include) {
            __typename
            id
            profile {
              displayName
              __typename
              ... on Account {
                accountType
                __typename
                ... on AdminAccount { adminLevel }
                ... on GuestAccount { guestToken }
              }
            }
          }
        }
      vars
        $skip, $include

    [1] b   after [0]
      merge
        userFromA
      in
        ... on User {
          __typename
          id
          profile { __typename ... on Profile { displayName } }
          profile {
            displayName
            __typename
            ... on Account {
              accountType
              __typename
              ... on AdminAccount { adminLevel }
              ... on GuestAccount { guestToken }
            }
          }
        }
      out
        ... on User {
          basicPermissions
          permissions @skip(if: $skip)
          ... on User @include(if: $include) { permissions }
        }
      vars
        $skip, $include
    ");

    Ok(())
}

#[test]
fn merged_conditional_inputs_stay_out_of_an_unconditional_call() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($skip: Boolean!, $include: Boolean!) {
          userFromA {
            basicPermissions
            permissions @skip(if: $skip)
            other: permissions @include(if: $include)
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-with-fragments.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $skip: Boolean!, $include: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        {
          userFromA {
            __typename
            id
            profile { __typename displayName }
            ... on User @skip(if: $skip) {
              __typename
              id
              profile {
                displayName
                __typename
                ... on Account {
                  accountType
                  __typename
                  ... on AdminAccount { adminLevel }
                  ... on GuestAccount { guestToken }
                }
              }
            }
            ... on User @include(if: $include) {
              __typename
              id
              profile {
                displayName
                __typename
                ... on Account {
                  accountType
                  __typename
                  ... on AdminAccount { adminLevel }
                  ... on GuestAccount { guestToken }
                }
              }
            }
          }
        }
      vars
        $skip, $include

    [1] b   after [0]
      merge
        userFromA
      in
        ... on User {
          __typename
          id
          profile { __typename ... on Profile { displayName } }
          profile {
            displayName
            __typename
            ... on Account {
              accountType
              __typename
              ... on AdminAccount { adminLevel }
              ... on GuestAccount { guestToken }
            }
          }
        }
      out
        ... on User {
          basicPermissions
          permissions @skip(if: $skip)
          other: permissions @include(if: $include)
        }
      vars
        $skip, $include
    ");

    Ok(())
}

/// `computed` requires fields of both union members. An `A` gets its key for `x` from `y`, a
/// `B` gets its key for `y` from `x`. One call per subgraph for both types would wait on itself.
#[test]
fn requires_over_union_members_with_crossed_keys() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          holder {
            computed
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-union-crossed-keys.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] r               -
      [1] x               [0]
      [2] y               [0]
      [3] x               [0], [2]
      [4] y               [0], [1]
      [5] z               [0], [1], [2], [3], [4]

    [0] r
      out
        {
          holder {
            __typename
            id
            u { __typename ... on A { __typename id } ... on B { __typename id } }
          }
        }

    [1] x   after [0]
      merge
        holder.u.@
      in
        ... on B { __typename id }
      out
        ... on B { yk }

    [2] y   after [0]
      merge
        holder.u.@
      in
        ... on A { __typename id }
      out
        ... on A { xk }

    [3] x   after [0], [2]
      merge
        holder.u.@
      in
        ... on A { __typename xk }
      out
        ... on A { aField }

    [4] y   after [0], [1]
      merge
        holder.u.@
      in
        ... on B { __typename yk }
      out
        ... on B { bField }

    [5] z   after [0], [1], [2], [3], [4]
      merge
        holder
      in
        ... on Holder { __typename id u { __typename ... on A { aField } ... on B { bField } } }
      out
        ... on Holder { computed }
    ");

    Ok(())
}
