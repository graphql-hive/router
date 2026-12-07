use crate::query_planner::{
    tests::testkit::{build_query_plan_with_defaults, init_logger},
    utils::parsing::parse_operation,
};
use std::error::Error;

// The "requires-with-argument-conflict" test from the Fed audit
#[test]
fn fed_audit_requires_with_argument_conflict() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          products {
            upc
            name
            shippingEstimate
            shippingEstimateEUR
            isExpensiveCategory
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-with-argument-conflict.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    fetches
      fetch               after
      [0] b               -
      [1] a               [0]

    [0] b
      out
        {
          products {
            upc
            name
            __typename
            price_b7a0b5ed: price(currency: "USD")
            weight
            price_1486c2a1: price(currency: "EUR")
            category { averagePrice_b7a0b5ed: averagePrice(currency: "USD") }
          }
        }

    [1] a   after [0]
      alias _e0
        merge
          products.@
        in
          ... on Product {
            __typename
            upc
            price_b7a0b5ed: price(currency: "USD")
            weight
            category { averagePrice_b7a0b5ed: averagePrice(currency: "USD") }
          }
        out
          ... on Product { shippingEstimate isExpensiveCategory }
      alias _e1
        merge
          products.@
        in
          ... on Product { __typename upc price_1486c2a1: price(currency: "EUR") weight }
        out
          ... on Product { shippingEstimateEUR }
    "#);

    Ok(())
}

// In this test, `comments(arg: 3)` conflicts with `comments(arg: 1)` in the `feed` field.
// But unlike the other cases in this file, the `comments` field is being queried only after a few other fetches
// are executed, so `comments(arg: 3)` is deeply nested inside the fetch-steps and not a direct descendant of the field that was aliased.
#[test]
fn requires_arguments_deeply_nested_requires() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          feed {
            author {
              id
            }
            comments(limit: 1) {
              id
            }
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/audit-requires-arguments.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] c               -
      [1] d               [0]
      [2] c               [1]
      [3] d               [0], [1], [2]

    [0] c
      out
        { feed { __typename id } }

    [1] d   after [0]
      merge
        feed.@
      in
        ... on Post { __typename id }
      out
        ... on Post {
          comments(limit: 1) { id }
          comments_899b8e08: comments(limit: 3) { __typename id }
        }

    [2] c   after [1]
      merge
        feed.@.comments_899b8e08.@
      in
        ... on Comment { __typename id }
      out
        ... on Comment { authorId }

    [3] d   after [0], [1], [2]
      merge
        feed.@
      in
        ... on Post { __typename id comments_899b8e08: comments(limit: 3) { authorId } }
      out
        ... on Post { author { id } }
    ");

    Ok(())
}

// Same as "requires_arguments_deeply_nested_requires" but this time with a variable.
// In this one we also make sure that the variable is used in the fetchstep ("variableUsages"). And we ensure it's not merged with other steps.
#[test]
fn requires_arguments_deeply_nested_requires_with_variable() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($limit: Int = 1) {
          feed {
            author {
              id
            }
            comments(limit: $limit) {
              id
            }
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/audit-requires-arguments.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $limit: Int = 1

    fetches
      fetch               after
      [0] c               -
      [1] d               [0]
      [2] c               [1]
      [3] d               [0], [1], [2]

    [0] c
      out
        { feed { __typename id } }

    [1] d   after [0]
      merge
        feed.@
      in
        ... on Post { __typename id }
      out
        ... on Post {
          comments(limit: $limit) { id }
          comments_899b8e08: comments(limit: 3) { __typename id }
        }
      vars
        $limit

    [2] c   after [1]
      merge
        feed.@.comments_899b8e08.@
      in
        ... on Comment { __typename id }
      out
        ... on Comment { authorId }

    [3] d   after [0], [1], [2]
      merge
        feed.@
      in
        ... on Post { __typename id comments_899b8e08: comments(limit: 3) { authorId } }
      out
        ... on Post { author { id } }
    ");

    Ok(())
}

// Same as "requires_arguments_deeply_nested_requires" but this time with a variables and fragments.
#[test]
fn requires_arguments_deeply_nested_requires_with_variables_and_fragments(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($limit: Int = 1) {
          feed {
            author {
              id
            }
            ...Foo
            ...Bar
          }
        }

        fragment Foo on Post {
          comments(limit: $limit) {
            id
          }
        }

        fragment Bar on Post {
          comments(limit: $limit) {
            id
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/audit-requires-arguments.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $limit: Int = 1

    fetches
      fetch               after
      [0] c               -
      [1] d               [0]
      [2] c               [1]
      [3] d               [0], [1], [2]

    [0] c
      out
        { feed { ...Foo ...Foo __typename id } }
        fragment Foo on Post { __typename id }

    [1] d   after [0]
      merge
        feed.@
      in
        ... on Post { __typename id }
      out
        ... on Post {
          comments(limit: $limit) { id }
          comments_899b8e08: comments(limit: 3) { __typename id }
        }
      vars
        $limit

    [2] c   after [1]
      merge
        feed.@.comments_899b8e08.@
      in
        ... on Comment { __typename id }
      out
        ... on Comment { authorId }

    [3] d   after [0], [1], [2]
      merge
        feed.@
      in
        ... on Post { __typename id comments_899b8e08: comments(limit: 3) { authorId } }
      out
        ... on Post { author { id } }
    ");

    Ok(())
}

// In this test, each one of the queries fields has a requirement with different arguments.
// This leads to a conflict when the fetch steps are built.
// The parent fetch can be grouped, but only if we alias the the output fields.
// Aliasing means that the child fetches cannot be grouped, and they need input_rewrite in order to be executed correctly.
#[test]
fn multiple_requires_with_args_that_conflicts() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          test {
            id
            fieldWithRequiresAndArgs # requires(fields: "otherField(arg: 2)")
            anotherWithRequiresAndArgs # requires(fields: "otherField(arg: 3)")
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-requires-args.supergraph.graphql",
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
        { test { id __typename } }

    [1] b   after [0]
      merge
        test
      in
        ... on Test { __typename id }
      out
        ... on Test { otherField_076eb7dc: otherField(arg: 2) otherField_e36c4099: otherField(arg: 3) }

    [2] a   after [0], [1]
      alias _e0
        merge
          test
        in
          ... on Test { __typename id otherField_076eb7dc: otherField(arg: 2) }
        out
          ... on Test { fieldWithRequiresAndArgs }
      alias _e1
        merge
          test
        in
          ... on Test { __typename id otherField_e36c4099: otherField(arg: 3) }
        out
          ... on Test { anotherWithRequiresAndArgs }
    ");

    Ok(())
}

// In this test, we have a user-request field, along with fields that have requirements.
// All use the same "otherField" to get the actual data, and they conflict if tried to be grouped.
// We make sure that "otherField(arg: 1)" remains as-is, while other conflicting fields (otherField(arg: 2) and otherField(arg: 3)) are being aliased.
// Each alias yields a input-rewrite, to make sure following fetchsteps can use it correctly.
#[test]
fn multiple_plain_field_and_requires_with_args_that_conflicts() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          test {
            id
            fieldWithRequiresAndArgs # requires(fields: "otherField(arg: 2)")
            anotherWithRequiresAndArgs # requires(fields: "otherField(arg: 3)")
            otherField(arg: 1)
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-requires-args.supergraph.graphql",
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
        { test { id __typename } }

    [1] b   after [0]
      merge
        test
      in
        ... on Test { __typename id }
      out
        ... on Test {
          otherField(arg: 1)
          otherField_076eb7dc: otherField(arg: 2)
          otherField_e36c4099: otherField(arg: 3)
        }

    [2] a   after [0], [1]
      alias _e0
        merge
          test
        in
          ... on Test { __typename id otherField_076eb7dc: otherField(arg: 2) }
        out
          ... on Test { fieldWithRequiresAndArgs }
      alias _e1
        merge
          test
        in
          ... on Test { __typename id otherField_e36c4099: otherField(arg: 3) }
        out
          ... on Test { anotherWithRequiresAndArgs }
    ");

    Ok(())
}

// In this test, we have a user-request field, along with fields that have requirements.
// All use the same "otherField" arguments, to get the actual data, so there is no conflict.
// Result is expected to be a single "otherField" field with the correct arguments, no aliases or rewrites are needed.
#[test]
fn multiple_plain_field_and_requires_with_args_that_does_not_conflicts_should_merge(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          test {
            id
            fieldWithRequiresAndArgs # requires(fields: "otherField(arg: 2)")
            otherField(arg: 2)
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-requires-args.supergraph.graphql",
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
        { test { id __typename } }

    [1] b   after [0]
      merge
        test
      in
        ... on Test { __typename id }
      out
        ... on Test { otherField(arg: 2) otherField_076eb7dc: otherField(arg: 2) }

    [2] a   after [0], [1]
      merge
        test
      in
        ... on Test { __typename id otherField_076eb7dc: otherField(arg: 2) }
      out
        ... on Test { fieldWithRequiresAndArgs }
    ");

    Ok(())
}

#[test]
fn simple_requires_arguments() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          test {
            id
            fieldWithRequiresAndArgs
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-requires-args.supergraph.graphql",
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
        { test { id __typename } }

    [1] b   after [0]
      merge
        test
      in
        ... on Test { __typename id }
      out
        ... on Test { otherField_076eb7dc: otherField(arg: 2) }

    [2] a   after [0], [1]
      merge
        test
      in
        ... on Test { __typename id otherField_076eb7dc: otherField(arg: 2) }
      out
        ... on Test { fieldWithRequiresAndArgs }
    ");

    Ok(())
}

#[test]
fn requires_with_arguments() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          feed {
            author {
              id
            }
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/arguments-requires.supergraph.graphql",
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
        ... on Post { comments_899b8e08: comments(limit: 3) { __typename id } }

    [2] a   after [1]
      merge
        feed.@.comments_899b8e08.@
      in
        ... on Comment { __typename id }
      out
        ... on Comment { somethingElse }

    [3] b   after [0], [1], [2]
      merge
        feed.@
      in
        ... on Post { __typename id comments_899b8e08: comments(limit: 3) { somethingElse } }
      out
        ... on Post { author { id } }
    ");

    Ok(())
}

#[test]
fn arguments_in_different_levels() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          album(id: "5") {
            albumType
            name
            genres
            tracks(limit: 5, offset: 10) {
              edges {
                node {
                  name
                }
              }
            }
          }

        }"#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/spotify-supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    fetches
      fetch               after
      [0] spotify         -

    [0] spotify
      out
        {
          album(id: "5") {
            albumType
            name
            genres
            tracks(limit: 5, offset: 10) { edges { node { name } } }
          }
        }
    "#);

    Ok(())
}

#[test]
fn arguments_and_variables() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query test($id: ID!, $limit: Int) {
          album(id: $id) {
            albumType
            name
            genres
            tracks(limit: $limit, offset: 10) {
              edges {
                node {
                  name
                }
              }
            }
          }

        }"#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/spotify-supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $id: ID!, $limit: Int

    fetches
      fetch               after
      [0] spotify         -

    [0] spotify
      out
        {
          album(id: $id) {
            albumType
            name
            genres
            tracks(limit: $limit, offset: 10) { edges { node { name } } }
          }
        }
      vars
        $id, $limit
    ");

    Ok(())
}

#[test]
fn arguments_with_aliases() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          firstProduct: productFromD(id: "1") {
            id
            name
            category {
              id
              name
              details
            }
          }
          secondProduct: productFromD(id: "2") {
            id
            name
            category {
              id
              name
              details
            }
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/parent-entity-call-complex.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    fetches
      fetch               after
      [0] d               -
      [1] a               [0]
      [2] b               [0]
      [3] c               [2]

    [0] d
      out
        {
          firstProduct: productFromD(id: "1") { ..._s2 }
          secondProduct: productFromD(id: "2") { ..._s2 }
        }
        fragment _s2 on Product { id name __typename }

    [1] a   after [0]
      merge
        firstProduct
        secondProduct
      in
        ... on Product { __typename id }
      out
        ... on Product { category { details } }

    [2] b   after [0]
      merge
        firstProduct
        secondProduct
      in
        ... on Product { __typename id }
      out
        ... on Product { category { id __typename } }

    [3] c   after [2]
      merge
        firstProduct.category
        secondProduct.category
      in
        ... on Category { __typename id }
      out
        ... on Category { name }
    "#);
    Ok(())
}

#[test]
fn arguments_variables_mixed() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query test($secondProductId: ID!) {
          firstProduct: productFromD(id: "1") {
            id
            name
            category {
              id
              name
              details
            }
          }
          secondProduct: productFromD(id: $secondProductId) {
            id
            name
            category {
              id
              name
              details
            }
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/parent-entity-call-complex.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    variables
      $secondProductId: ID!

    fetches
      fetch               after
      [0] d               -
      [1] a               [0]
      [2] b               [0]
      [3] c               [2]

    [0] d
      out
        {
          firstProduct: productFromD(id: "1") { ..._s2 }
          secondProduct: productFromD(id: $secondProductId) { ..._s2 }
        }
        fragment _s2 on Product { id name __typename }
      vars
        $secondProductId

    [1] a   after [0]
      merge
        firstProduct
        secondProduct
      in
        ... on Product { __typename id }
      out
        ... on Product { category { details } }

    [2] b   after [0]
      merge
        firstProduct
        secondProduct
      in
        ... on Product { __typename id }
      out
        ... on Product { category { id __typename } }

    [3] c   after [2]
      merge
        firstProduct.category
        secondProduct.category
      in
        ... on Category { __typename id }
      out
        ... on Category { name }
    "#);

    Ok(())
}

/// Same idea as `fed_audit_requires_with_argument_conflict`, but the `Order` comes out of an
/// `_entities` fetch. `usd` needs `price(currency: "USD")` and `eur` needs
/// `price(currency: "EUR")`, both from `orders`, so the second one is sent as
/// `_internal_qp_alias_0`.
///
/// `eur`'s `_entities` call has to read `price: _internal_qp_alias_0`, like in the audit case.
/// We used to send plain `price` - the USD value - to both, because the alias was recorded
/// from `orders.@` and looked up as if it started at the `user` fetch's root. See the matching
/// e2e test in `e2e/src/issues/mod.rs`.
#[test]
fn requires_with_argument_conflict_after_entity_hop() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          user {
            orders {
              usd
              eur
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-argument-conflict-after-hop.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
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
          orders {
            __typename
            id
            price_b7a0b5ed: price(currency: "USD")
            price_1486c2a1: price(currency: "EUR")
          }
        }

    [2] catalog   after [1]
      alias _e0
        merge
          user.orders.@
        in
          ... on Order { __typename id price_b7a0b5ed: price(currency: "USD") }
        out
          ... on Order { usd }
      alias _e1
        merge
          user.orders.@
        in
          ... on Order { __typename id price_1486c2a1: price(currency: "EUR") }
        out
          ... on Order { eur }
    "#);

    Ok(())
}

/// https://github.com/graphql-hive/router/issues/1829
///
/// `expensiveUsdCategory` needs `category { averagePrice(currency: "USD") }` and
/// `expensiveEurCategory` needs `category { averagePrice(currency: "EUR") }`. The EUR one is
/// `_internal_qp_alias_0` inside `category`, so the two calls to `a` can't share one input.
#[test]
fn requires_with_nested_argument_conflict() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          products {
            upc
            usdAverage: category { averagePrice(currency: "USD") }
            expensiveUsdCategory
            expensiveEurCategory
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-nested-argument-conflict.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    fetches
      fetch               after
      [0] b               -
      [1] a               [0]

    [0] b
      out
        {
          products {
            upc
            usdAverage: category { averagePrice(currency: "USD") }
            __typename
            category {
              averagePrice_b7a0b5ed: averagePrice(currency: "USD")
              averagePrice_1486c2a1: averagePrice(currency: "EUR")
            }
          }
        }

    [1] a   after [0]
      alias _e0
        merge
          products.@
        in
          ... on Product {
            __typename
            upc
            category { averagePrice_b7a0b5ed: averagePrice(currency: "USD") }
          }
        out
          ... on Product { expensiveUsdCategory }
      alias _e1
        merge
          products.@
        in
          ... on Product {
            __typename
            upc
            category { averagePrice_1486c2a1: averagePrice(currency: "EUR") }
          }
        out
          ... on Product { expensiveEurCategory }
    "#);

    Ok(())
}

/// `expensiveUsdCategory` and `cheapUsdCategory` both need `category { averagePrice(currency: "USD") }`,
/// so the two calls to `a` can share one input and go out as one.
#[test]
fn requires_with_same_nested_arguments_share_a_call() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          products {
            expensiveUsdCategory
            cheapUsdCategory
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-nested-argument-conflict.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    fetches
      fetch               after
      [0] b               -
      [1] a               [0]

    [0] b
      out
        {
          products { __typename upc category { averagePrice_b7a0b5ed: averagePrice(currency: "USD") } }
        }

    [1] a   after [0]
      merge
        products.@
      in
        ... on Product {
          __typename
          upc
          category { averagePrice_b7a0b5ed: averagePrice(currency: "USD") }
          category { averagePrice_b7a0b5ed: averagePrice(currency: "USD") }
        }
      out
        ... on Product { expensiveUsdCategory cheapUsdCategory }
    "#);

    Ok(())
}
