use crate::query_planner::{
    tests::testkit::{build_query_plan_with_defaults, init_logger},
    utils::parsing::parse_operation,
};
use std::error::Error;

#[test]
fn query_on_renamed_root_query_type() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          product(id: "1") {
            name
            price
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/renamed-root-types.supergraph.graphql",
        document,
    )?;

    // Display format should not show 'mutation' keyword (it's a query)
    let display = format!("{}", query_plan);
    assert!(
        !display.contains("mutation"),
        "Display should not contain 'mutation' keyword for a query operation:\n{}",
        display
    );

    insta::assert_snapshot!(display, @r#"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { product(id: "1") { name price } }
    "#);

    Ok(())
}

#[test]
fn mutation_on_renamed_root_mutation_type() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        mutation {
          addProduct(input: { name: "new", price: 599.99 }) {
            name
            price
            isExpensive
            isAvailable
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/renamed-root-types.supergraph.graphql",
        document,
    )?;

    // Display format should show 'mutation' keyword
    let display = format!("{}", query_plan);
    assert!(
        display.contains("mutation"),
        "Display should contain 'mutation' keyword for a mutation operation:\n{}",
        display
    );

    insta::assert_snapshot!(display, @r#"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { addProduct(input: {name: "new", price: 599.99}) { name price __typename id } }
      mutation

    [1] b   after [0]
      merge
        addProduct
      in
        ... on Product { __typename id price }
      out
        ... on Product { isAvailable isExpensive }
    "#);

    Ok(())
}
