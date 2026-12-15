use crate::query_planner::{
    tests::testkit::{build_query_plan_with_defaults, init_logger},
    utils::parsing::parse_operation,
};
use std::error::Error;

#[test]
fn testing() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
            query {
              products {
                price {
                  amount
                  currency
                }
                isAvailable
              }
            }"#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/testing.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] store           -
      [1] info            [0]
      [2] cost            [0], [1]

    [0] store
      out
        { products { __typename id } }

    [1] info   after [0]
      merge
        products
      in
        ... on Product { __typename id }
      out
        ... on Product { isAvailable uuid }

    [2] cost   after [0], [1]
      merge
        products
      in
        ... on Product { __typename uuid }
      out
        ... on Product { price { amount currency } }
    ");

    Ok(())
}

#[test]
fn parent_entity_call() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          products {
            category {
              details {
                products
              }
            }
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/parent-entity-call.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] c               [0]

    [0] a
      out
        { products { category { __typename } __typename id pid } }

    [1] c   after [0]
      merge
        products.@
      in
        ... on Product { __typename id pid }
      out
        ... on Product { category { details { products } } }
    ");

    Ok(())
}

#[test]
fn parent_entity_call_complex() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          productFromD(id: "1") {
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
        { productFromD(id: "1") { id name __typename } }

    [1] a   after [0]
      merge
        productFromD
      in
        ... on Product { __typename id }
      out
        ... on Product { category { details } }

    [2] b   after [0]
      merge
        productFromD
      in
        ... on Product { __typename id }
      out
        ... on Product { category { id __typename } }

    [3] c   after [2]
      merge
        productFromD.category
      in
        ... on Category { __typename id }
      out
        ... on Category { name }
    "#);

    Ok(())
}

#[test]
fn complex_entity_call() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          topProducts {
            products {
              id
              price {
                price
              }
            }
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/complex-entity-call.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] products        -
      [1] link            [0]
      [2] price           [0], [1]

    [0] products
      out
        { topProducts { products { id __typename category { id tag } } } }

    [1] link   after [0]
      merge
        topProducts.products.@
      in
        ... on Product { __typename id }
      out
        ... on Product { pid }

    [2] price   after [0], [1]
      merge
        topProducts.products.@
      in
        ... on Product { __typename id pid category { id tag } }
      out
        ... on Product { price { price } }
    ");

    Ok(())
}

/// Entities inside lists of lists. Every list is a `@` in the path the executor walks, so
/// `cube: [[[Product]]]` is `cube.@.@.@`. With one `@` per field instead, the products of `cube`
/// were sent as lists of products, and `grid { reviews { body } }` never reached the reviews.
#[test]
fn entities_inside_lists_of_lists() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
            query {
              grid {
                name
                reviews {
                  body
                }
              }
              cube {
                name
              }
            }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/nested-entity-lists.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] catalog         -
      [1] products        [0]
      [2] reviews         [1]

    [0] catalog
      out
        { grid { ..._s2 } cube { ..._s2 } }
        fragment _s2 on Product { __typename id }

    [1] products   after [0]
      alias _e0
        merge
          grid.@.@
        in
          ... on Product { __typename id }
        out
          ... on Product { ..._u8 reviews { __typename id } }
      alias _e1
        merge
          cube.@.@.@
        in
          ... on Product { __typename id }
        out
          ... on Product { ..._u8 }
      fragments
        fragment _u8 on Product { name }

    [2] reviews   after [1]
      merge
        grid.@.@.reviews.@.@
      in
        ... on Review { __typename id }
      out
        ... on Review { body }
    ");

    Ok(())
}

#[test]
fn a_field_another_owner_has_stays_put_when_that_owner_cant_be_keyed() -> Result<(), Box<dyn Error>>
{
    // `price` has `first` too, but its ProductList key needs `category.tag`,
    // which only it has: `category` comes from `products` by `first`'s id
    let query_plan = build_query_plan_with_defaults(
        "fixture/products-list/supergraph.graphql",
        parse_operation("{ topProducts { first { category { tag } } } }"),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] products        -
      [1] link            [0]
      [2] list            [0], [1]
      [3] products        [2]

    [0] products
      out
        { topProducts { __typename products { id __typename } } }

    [1] link   after [0]
      merge
        topProducts.products.@
      in
        ... on Product { __typename id }
      out
        ... on Product { pid }

    [2] list   after [0], [1]
      merge
        topProducts
      in
        ... on ProductList { __typename products { id pid } }
      out
        ... on ProductList { first { __typename id } }

    [3] products   after [2]
      merge
        topProducts.first
      in
        ... on Product { __typename id }
      out
        ... on Product { category { tag } }
    ");
    Ok(())
}

/// `c` needs `email`, which `b` and `d` both have. `d` is fetched anyway, so
/// `email` comes with it, whichever field is written first.
#[test]
fn key_field_comes_from_a_fetch_already_there() -> Result<(), Box<dyn Error>> {
    init_logger();
    for query in ["{ user { c d } }", "{ user { d c } }"] {
        let query_plan = build_query_plan_with_defaults(
            "fixture/tests/key-from-a-fetch-already-there.supergraph.graphql",
            parse_operation(query),
        )?;
        // the fetch list only: field order inside a fetch follows the query
        let text = format!("{}", query_plan);
        let fetches = text.split("\n\n").next().unwrap();
        insta::allow_duplicates! {
            insta::assert_snapshot!(fetches, @r"
            fetches
              fetch               after
              [0] a               -
              [1] d               [0]
              [2] c               [0], [1]
            ");
        }
    }
    Ok(())
}
