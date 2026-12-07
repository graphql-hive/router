use crate::query_planner::{
    tests::testkit::{build_query_plan_with_defaults, init_logger},
    utils::parsing::parse_operation,
};
use std::error::Error;

#[test]
fn simple_requires_provides() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          me {
            reviews {
              id
              author {
                id
                username
              }
              product {
                inStock
              }
            }
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-provides.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] accounts        -
      [1] reviews         [0]
      [2] inventory       [1]

    [0] accounts
      out
        { me { __typename id } }

    [1] reviews   after [0]
      merge
        me
      in
        ... on User { __typename id }
      out
        ... on User { reviews { id author { id username } product { __typename upc } } }

    [2] inventory   after [1]
      merge
        me.reviews.@.product
      in
        ... on Product { __typename upc }
      out
        ... on Product { inStock }
    ");

    Ok(())
}

// https://github.com/graphql-hive/router/issues/1455
#[test]
fn provides_fieldset_with_typename_and_requires() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          review {
            author {
              username
              __typename
            }
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/provides-requires-typename.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] reviews         -
      [1] secrets         [0]
      [2] reviews         [0], [1]

    [0] reviews
      out
        { review { __typename id } }

    [1] secrets   after [0]
      merge
        review
      in
        ... on Review { __typename id }
      out
        ... on Review { secret }

    [2] reviews   after [0], [1]
      merge
        review
      in
        ... on Review { __typename id secret }
      out
        ... on Review { author { username __typename } }
    ");
    Ok(())
}

/// `label @requires(fields: "name")` on a `User` nested in the entity call for another `User`.
/// The keys for the `names` hop go into that entity call at `other`, not into its parent.
#[test]
fn requires_on_same_type_nested_in_entity_call() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          user {
            other {
              label
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-nested-same-type.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] users           -
      [1] social          [0]
      [2] names           [1]
      [3] social          [1], [2]

    [0] users
      out
        { user { __typename id } }

    [1] social   after [0]
      merge
        user
      in
        ... on User { __typename id }
      out
        ... on User { other { __typename id } }

    [2] names   after [1]
      merge
        user.other
      in
        ... on User { __typename id }
      out
        ... on User { name }

    [3] social   after [1], [2]
      merge
        user.other
      in
        ... on User { __typename id name }
      out
        ... on User { label }
    ");

    Ok(())
}

/// Same as above, with a `@provides` field on the way. `other` is a plain `User`, so `name`
/// still comes from `names`.
#[test]
fn requires_on_same_type_nested_under_provides() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          user {
            related {
              other {
                label
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-nested-same-type.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] users           -
      [1] social          [0]
      [2] names           [1]
      [3] social          [1], [2]

    [0] users
      out
        { user { __typename id } }

    [1] social   after [0]
      merge
        user
      in
        ... on User { __typename id }
      out
        ... on User { related { other { __typename id } } }

    [2] names   after [1]
      merge
        user.related.other
      in
        ... on User { __typename id }
      out
        ... on User { name }

    [3] social   after [1], [2]
      merge
        user.related.other
      in
        ... on User { __typename id name }
      out
        ... on User { label }
    ");

    Ok(())
}

/// `User.orders @provides(fields: "item { ... on Book { isbn } }")`, where `item` is a
/// `Book | Movie` union. The copy's `item` only leads to the provided `Book`, while the plain
/// `item` also leads to `Movie`. So the plain route has to stay, or `... on Movie { title }` is
/// dropped from the plan.
#[test]
fn provided_union_keeps_members_that_are_not_provided() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          user {
            orders {
              item {
                ... on Book {
                  isbn
                  stock
                }
                ... on Movie {
                  title
                }
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/provides-union-member.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] users           -
      [1] orders          [0]
      [2] catalog         [1]

    [0] users
      out
        { user { __typename id } }

    [1] orders   after [0]
      merge
        user
      in
        ... on User { __typename id }
      out
        ... on User {
          orders { item { ... on Book { isbn stock } ... on Movie { __typename id } __typename } }
        }

    [2] catalog   after [1]
      merge
        user.orders.@.item
      in
        ... on Movie { __typename id }
      out
        ... on Movie { title }
    ");

    Ok(())
}

/// `User.orders @provides(fields: "sku ...")` and `Store.orders @provides(fields: "weight")` both
/// lead to `Order` in `orders`. Each one only provides its own fields, so under `Store.orders`
/// `sku` has to come from `catalog`.
#[test]
fn provides_does_not_leak_to_another_parent() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          store {
            orders {
              sku
              weight
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/provides-scope.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] catalog         -
      [1] orders          [0]
      [2] catalog         [1]

    [0] catalog
      out
        { store { __typename id } }

    [1] orders   after [0]
      merge
        store
      in
        ... on Store { __typename id }
      out
        ... on Store { orders { weight __typename id } }

    [2] catalog   after [1]
      merge
        store.orders.@
      in
        ... on Order { __typename id }
      out
        ... on Order { sku }
    ");

    Ok(())
}

/// `User.pastOrders` returns `Order` like `User.orders`, but has no `@provides`.
#[test]
fn provides_does_not_apply_to_another_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          user {
            pastOrders {
              sku
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/provides-scope.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] users           -
      [1] orders          [0]
      [2] catalog         [1]

    [0] users
      out
        { user { __typename id } }

    [1] orders   after [0]
      merge
        user
      in
        ... on User { __typename id }
      out
        ... on User { pastOrders { __typename id } }

    [2] catalog   after [1]
      merge
        user.pastOrders.@
      in
        ... on Order { __typename id }
      out
        ... on Order { sku }
    ");

    Ok(())
}

/// `User.orders` copies `ZOrder` before `ZOrder.product @provides(fields: "name")` is handled,
/// because `User` sorts first. The copy still has to get `name` under `product`, `Product` has
/// no key to fetch it from `catalog`.
#[test]
fn provides_reaches_copies_made_earlier() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          user {
            orders {
              sku
              product {
                name
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/provides-copies.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] users           -
      [1] orders          [0]

    [0] users
      out
        { user { __typename id } }

    [1] orders   after [0]
      merge
        user
      in
        ... on User { __typename id }
      out
        ... on User { orders { sku product { name } } }
    ");

    Ok(())
}

/// `User.orders @provides(fields: "sku")`, so `orders` can return `sku` for those orders, and
/// `Order.name @requires(fields: "sku")` lives in `orders` too. So both come from the same
/// fetch: `orders { sku name }`.
///
/// We used to ignore the provided `sku`, fetch it from `catalog`, and then go back to `orders`
/// for `name` - 4 fetches instead of 2.
#[test]
fn requires_provided_after_entity_hop() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          user {
            orders {
              name
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-provided-after-hop.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] users           -
      [1] orders          [0]

    [0] users
      out
        { user { __typename id } }

    [1] orders   after [0]
      merge
        user
      in
        ... on User { __typename id }
      out
        ... on User { orders { sku name } }
    ");

    Ok(())
}

/// Like `requires_provided_after_entity_hop`, but `name` requires `sku weight` and only `sku` is
/// provided. `weight` needs an entity call to `catalog` anyway, so `name` has to go through the
/// usual `@requires` steps.
///
/// The provided `sku` comes from the `orders` fetch under `User.orders`, and only `weight` from
/// `catalog`. It must not end up in an `_entities` call to `orders`: `sku` is `@external` there,
/// so `orders` can only return it under `User.orders`. The `@include` keeps the requirement
/// fetches apart, which is what used to hide this.
#[test]
fn requires_partly_provided_after_entity_hop() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($x: Boolean!) {
          user {
            orders {
              name @include(if: $x)
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-partly-provided-after-hop.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $x: Boolean!

    fetches
      fetch               after
      [0] users           -
      [1] orders          [0]
      [2] catalog         [1]
      [3] orders          [1], [2]

    [0] users
      out
        { user { __typename id } }

    [1] orders   after [0]
      merge
        user
      in
        ... on User { __typename id }
      out
        ... on User { orders { __typename ... on Order @include(if: $x) { __typename id sku } } }
      vars
        $x

    [2] catalog   after [1]
      merge
        user.orders.@
      in
        ... on Order { __typename id }
      out
        ... on Order { ... on Order @include(if: $x) { weight } }
      vars
        $x

    [3] orders   after [1], [2]
      merge
        user.orders.@
      in
        ... on Order { __typename id sku weight }
      out
        ... on Order { name @include(if: $x) }
      vars
        $x
    ");

    Ok(())
}

/// `User.orders @provides(fields: "item { ... on Book { isbn } }")`, where `item` is a
/// `Book | Movie` union, and `Order.label @requires(fields: "item { ... on Book { isbn } }")`
/// lives in `orders` too. The provided `isbn` sits behind a type condition, so both still come
/// from the same fetch.
#[test]
fn requires_provided_through_type_condition() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          user {
            orders {
              label
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/provides-union-member.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] users           -
      [1] orders          [0]

    [0] users
      out
        { user { __typename id } }

    [1] orders   after [0]
      merge
        user
      in
        ... on User { __typename id }
      out
        ... on User { orders { item { __typename ... on Book { isbn } } label } }
    ");

    Ok(())
}

/// `mediaLabel @requires(fields: "media { ... on Book { isbn } }")`, where `media` is an
/// interface, and `User.orders` provides `media { ... on Book { isbn } }`. Both come from the
/// same fetch.
#[test]
fn requires_provided_through_interface_condition() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          user {
            orders {
              mediaLabel
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/provides-scope.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] users           -
      [1] orders          [0]

    [0] users
      out
        { user { __typename id } }

    [1] orders   after [0]
      merge
        user
      in
        ... on User { __typename id }
      out
        ... on User { orders { media { __typename ... on Book { isbn } } mediaLabel } }
    ");

    Ok(())
}

/// `User.related: User! @provides(fields: "name")` copies `User` itself, so `related` on the copy
/// has to provide `name` too. The `@requires` of `label` is then met in place at every level.
#[test]
fn provides_on_field_returning_its_own_type() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          user {
            label
            related {
              label
              related {
                label
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/provides-copies.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] users           -
      [1] names           [0]
      [2] social          [0], [1]

    [0] users
      out
        { user { __typename id } }

    [1] names   after [0]
      merge
        user
      in
        ... on User { __typename id }
      out
        ... on User { name }

    [2] social   after [0], [1]
      alias _e0
        merge
          user
        in
          ... on User { __typename id }
        out
          ... on User { related { name label related { name label } } }
      alias _e1
        merge
          user
        in
          ... on User { __typename id name }
        out
          ... on User { label }
    ");

    Ok(())
}
