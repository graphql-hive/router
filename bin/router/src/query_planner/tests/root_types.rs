use crate::query_planner::{
    tests::testkit::{build_query_plan_from_sdl, build_query_plan_with_defaults, init_logger},
    utils::parsing::parse_operation,
};
use std::error::Error;

#[test]
fn shared_root() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          product {
            id
            name {
              id
              brand
              model
            }
            category {
              id
              name
            }
            price {
              id
              amount
              currency
            }
          }
        }"#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/shared-root.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] category        -
      [1] name            -
      [2] price           -

    [0] category
      out
        { product { id category { id name } } }

    [1] name
      out
        { product { name { id brand model } } }

    [2] price
      out
        { product { price { id amount currency } } }
    ");

    Ok(())
}

#[test]
fn shareable_subscription_field_uses_one_stream() -> Result<(), Box<dyn Error>> {
    init_logger();
    // `orderUpdated` lives in both subgraphs, `total` only in a and `eta` only in b.
    // Two streams can't be put together, so one subgraph streams
    // and the rest comes through an entity call on each event.
    // Composition rejects a subscription field in more than one subgraph, @shareable or not,
    // so Hive never hands us this schema. The planner should still stream from one subgraph.
    let supergraph = r#"
        enum join__Graph {
            A @join__graph(name: "a", url: "")
            B @join__graph(name: "b", url: "")
        }
        type Query @join__type(graph: A) @join__type(graph: B) {
            ping: Boolean @join__field(graph: A)
        }
        type Subscription @join__type(graph: A) @join__type(graph: B) {
            orderUpdated: Order
        }
        type Order @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
            id: ID!
            total: Int @join__field(graph: A)
            eta: String @join__field(graph: B)
        }
    "#;
    let query_plan = build_query_plan_from_sdl(
        supergraph,
        parse_operation("subscription { orderUpdated { total eta } }"),
        Default::default(),
        Default::default(),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a subscription  -
      [1] b               [0]

    [0] a subscription
      out
        { orderUpdated { total __typename id } }

    [1] b   after [0]
      merge
        orderUpdated
      in
        ... on Order { __typename id }
      out
        ... on Order { eta }
    ");

    Ok(())
}
