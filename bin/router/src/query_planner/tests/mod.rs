mod alias;
mod arguments;
mod context;
mod defer;
mod defer_plans;
mod fragments;
mod include_skip;
mod interface;
mod interface_object;
mod interface_object_with_requires;
mod issues;
mod mutations;
mod object_entities;
mod override_requires;
mod overrides;
mod provides;
mod renamed_root_types;
mod requires;
mod requires_circular;
mod requires_fragments;
mod requires_provides;
mod requires_requires;
mod root_reentry;
mod root_types;
pub(crate) mod testkit;
mod union;

use crate::query_planner::{
    tests::testkit::{build_query_plan_with_defaults, init_logger},
    utils::parsing::parse_operation,
};

#[test]
fn test_bench_operation() -> Result<(), Box<dyn std::error::Error>> {
    init_logger();
    let document = parse_operation(
        &std::fs::read_to_string("../../bench/operation.graphql")
            .expect("Unable to read input file"),
    );
    let query_plan = build_query_plan_with_defaults("../../bench/supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] accounts        -
      [1] products        -
      [2] reviews         [0], [1]
      [3] accounts        [2]
      [4] products        [2]
      [5] inventory       [1], [2], [4]

    [0] accounts
      out
        { users { id username name __typename } }

    [1] products
      out
        { topProducts { name price upc weight __typename } }

    [2] reviews   after [0], [1]
      alias _e0
        merge
          users.@
        in
          ... on User { __typename id }
        out
          ... on User { reviews { ...Review product { ...Product reviews { ..._s26 } } } }
      alias _e1
        merge
          topProducts.@
        in
          ... on Product { __typename upc }
        out
          ... on Product { reviews { ..._s26 } }
      fragments
        fragment Review on Review { id body }
        fragment Product on Product { upc __typename }
        fragment _s26 on Review {
          ...Review
          author { id username __typename reviews { ...Review product { ...Product } } }
        }

    [3] accounts   after [2]
      merge
        users.@.reviews.@.product.reviews.@.author
        topProducts.@.reviews.@.author
      in
        ... on User { __typename id }
      out
        ... on User { name }

    [4] products   after [2]
      merge
        users.@.reviews.@.product
        users.@.reviews.@.product.reviews.@.author.reviews.@.product
        topProducts.@.reviews.@.author.reviews.@.product
      in
        ... on Product { __typename upc }
      out
        ... on Product { name price weight }

    [5] inventory   after [1], [2], [4]
      alias _e0
        merge
          users.@.reviews.@.product
          users.@.reviews.@.product.reviews.@.author.reviews.@.product
          topProducts.@.reviews.@.author.reviews.@.product
        in
          ... on Product { __typename upc }
        out
          ... on Product { ..._u50 }
      alias _e1
        merge
          users.@.reviews.@.product
          users.@.reviews.@.product.reviews.@.author.reviews.@.product
          topProducts.@.reviews.@.author.reviews.@.product
        in
          ... on Product { __typename upc price weight }
        out
          ... on Product { ..._u68 }
      alias _e2
        merge
          topProducts.@
        in
          ... on Product { __typename upc price weight }
        out
          ... on Product { ..._u50 ..._u68 }
      fragments
        fragment _u50 on Product { inStock }
        fragment _u68 on Product { shippingEstimate }
    ");

    Ok(())
}
