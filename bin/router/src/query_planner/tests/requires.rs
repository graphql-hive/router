use crate::query_planner::{
    tests::testkit::{build_query_plan_with_defaults, init_logger},
    utils::parsing::parse_operation,
};
use std::error::Error;

#[test]
fn two_same_service_calls_with_args_conflicts() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          products {
            isExpensive # price(withDiscount: false)
            reducedPrice # price(withDiscount: true)
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/two-same-service-calls.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] inventory       -
      [1] products        [0]
      [2] inventory       [0], [1]

    [0] inventory
      out
        { products { __typename upc } }

    [1] products   after [0]
      merge
        products.@
      in
        ... on Product { __typename upc }
      out
        ... on Product {
          price_c926c019: price(withDiscount: true)
          price_dd40a5bc: price(withDiscount: false)
        }

    [2] inventory   after [0], [1]
      alias _e0
        merge
          products.@
        in
          ... on Product { __typename upc price_c926c019: price(withDiscount: true) }
        out
          ... on Product { isExpensive }
      alias _e1
        merge
          products.@
        in
          ... on Product { __typename upc price_dd40a5bc: price(withDiscount: false) }
        out
          ... on Product { reducedPrice }
    ");

    Ok(())
}

#[test]
fn two_same_service_calls() -> Result<(), Box<dyn Error>> {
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
        "fixture/tests/two-same-service-calls.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] inventory       -
      [1] products        [0]
      [2] inventory       [0], [1]

    [0] inventory
      out
        { products { __typename upc } }

    [1] products   after [0]
      merge
        products.@
      in
        ... on Product { __typename upc }
      out
        ... on Product { price_c926c019: price(withDiscount: true) }

    [2] inventory   after [0], [1]
      merge
        products.@
      in
        ... on Product { __typename upc price_c926c019: price(withDiscount: true) }
      out
        ... on Product { isExpensive }
    ");

    Ok(())
}

#[test]
fn simplest_requires() -> Result<(), Box<dyn Error>> {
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
        "fixture/tests/simplest-requires.supergraph.graphql",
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
        ... on Product { __typename upc price }
      out
        ... on Product { isExpensive }
    ");

    Ok(())
}

#[test]
fn simplest_requires_with_local_sibling() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          products {
            isExpensive
            isAvailable
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-local-sibling.supergraph.graphql",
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
        ... on Product { __typename upc price }
      out
        ... on Product { isAvailable isExpensive }
    ");

    Ok(())
}

#[test]
fn simple_requires() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          products {
            shippingEstimate
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] products        -
      [1] inventory       [0]

    [0] products
      out
        { products { __typename upc price weight } }

    [1] inventory   after [0]
      merge
        products.@
      in
        ... on Product { __typename upc price weight }
      out
        ... on Product { shippingEstimate }
    ");

    Ok(())
}

#[test]
fn two_fields_same_subgraph_same_requirement() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          products {
            shippingEstimate
            shippingEstimate2
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/two_fields_same_subgraph_same_requirement.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] products        -
      [1] inventory       [0]

    [0] products
      out
        { products { __typename upc price weight } }

    [1] inventory   after [0]
      merge
        products.@
      in
        ... on Product { __typename upc price weight price weight }
      out
        ... on Product { shippingEstimate shippingEstimate2 }
    ");

    Ok(())
}

#[test]
fn simple_requires_with_child() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          products {
            shippingEstimate {
              price
            }
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple_requires_with_child.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] products        -
      [1] inventory       [0]

    [0] products
      out
        { products { __typename upc price weight } }

    [1] inventory   after [0]
      merge
        products.@
      in
        ... on Product { __typename upc price weight }
      out
        ... on Product { shippingEstimate { price } }
    ");

    Ok(())
}

#[test]
fn keys_mashup() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          b {
            id
            a {
              id
              name
              nameInB
            }
          }
        }"#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/keys-mashup.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -
      [1] a               [0]
      [2] b               [0], [1]

    [0] b
      out
        { b { id a { id __typename compositeId { two three } } } }

    [1] a   after [0]
      merge
        b.a.@
      in
        ... on A { __typename id }
      out
        ... on A { name }

    [2] b   after [0], [1]
      merge
        b.a.@
      in
        ... on A { __typename id compositeId { two three } name }
      out
        ... on A { nameInB }
    ");

    Ok(())
}

#[test]
fn deep_requires() -> Result<(), Box<dyn Error>> {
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
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/deep-requires.supergraph.graphql", document)?;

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
        ... on Comment { authorId }

    [3] b   after [0], [1], [2]
      merge
        feed.@
      in
        ... on Post { __typename id comments_899b8e08: comments(limit: 3) { authorId } }
      out
        ... on Post { author { id } }
    ");

    Ok(())
}

#[test]
/// related: https://github.com/graphql-hive/router/issues/1070
///
/// this test confirms that a re-entry `_entities`
fn requires_reentry_selects_entity_typename() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          productSearchResult(partialCriteria: "partialCriteria") {
            bestOffer {
              price
            }
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/nested-key-requires-reentry.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    fetches
      fetch               after
      [0] subgraph-a      -
      [1] subgraph-b      [0]
      [2] subgraph-a      [0], [1]

    [0] subgraph-a
      out
        {
          productSearchResult(partialCriteria: "partialCriteria") {
            __typename
            searchCriteria { partialCriteria __typename }
          }
        }

    [1] subgraph-b   after [0]
      merge
        productSearchResult.searchCriteria
      in
        ... on ProductSearchCriteria { __typename partialCriteria }
      out
        ... on ProductSearchCriteria { fullCriteria }

    [2] subgraph-a   after [0], [1]
      merge
        productSearchResult
      in
        ... on ProductSearchResultResponse {
          __typename
          searchCriteria { partialCriteria }
          searchCriteria { fullCriteria }
        }
      out
        ... on ProductSearchResultResponse { bestOffer { price } }
    "#);

    Ok(())
}

/// related: https://github.com/graphql-hive/router/issues/1539
///
/// `Order.name` requires `grade`, and `grade` requires `sku`.
/// Each of them sits on an `Order` that came out of an `_entities` fetch,
/// so each required field should be added to the fetch that already resolves its parent.
#[test]
fn chained_requires_after_entity_hop() -> Result<(), Box<dyn Error>> {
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
        "fixture/tests/chained-requires-after-hop.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] users           -
      [1] orders          [0]
      [2] grading         [1]
      [3] catalog         [1], [2]

    [0] users
      out
        { user { __typename id } }

    [1] orders   after [0]
      merge
        user
      in
        ... on User { __typename id }
      out
        ... on User { orders { __typename id sku } }

    [2] grading   after [1]
      merge
        user.orders.@
      in
        ... on Order { __typename id sku }
      out
        ... on Order { grade }

    [3] catalog   after [1], [2]
      merge
        user.orders.@
      in
        ... on Order { __typename id grade }
      out
        ... on Order { name }
    ");

    Ok(())
}

/// Related: https://github.com/graphql-hive/router/issues/1539
///
/// `@requires(fields: "sku weight")`, where `sku` comes from the subgraph that resolved the parent,
/// and `weight` from a third one.
/// Only `sku` can be added to the parent fetch.
/// `weight` still needs a fetch of its own.
#[test]
fn requires_from_two_subgraphs_after_entity_hop() -> Result<(), Box<dyn Error>> {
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
        "fixture/tests/requires-from-two-subgraphs.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] users           -
      [1] orders          [0]
      [2] warehouse       [1]
      [3] catalog         [1], [2]

    [0] users
      out
        { user { __typename id } }

    [1] orders   after [0]
      merge
        user
      in
        ... on User { __typename id }
      out
        ... on User { orders { __typename id sku } }

    [2] warehouse   after [1]
      merge
        user.orders.@
      in
        ... on Order { __typename id }
      out
        ... on Order { weight }

    [3] catalog   after [1], [2]
      merge
        user.orders.@
      in
        ... on Order { __typename id sku weight }
      out
        ... on Order { name }
    ");

    Ok(())
}

/// Related: https://github.com/graphql-hive/router/issues/1539
///
/// The `@requires` sits two entity hops down (`user -> cart -> orders`).
/// The required field should go into the fetch that resolved the last hop.
#[test]
fn requires_after_two_entity_hops() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          user {
            cart {
              orders {
                name
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-after-two-hops.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] c               [1]
      [3] catalog         [2]

    [0] a
      out
        { user { __typename id } }

    [1] b   after [0]
      merge
        user
      in
        ... on User { __typename id }
      out
        ... on User { cart { __typename id } }

    [2] c   after [1]
      merge
        user.cart
      in
        ... on Cart { __typename id }
      out
        ... on Cart { orders { __typename id sku } }

    [3] catalog   after [2]
      merge
        user.cart.orders.@
      in
        ... on Order { __typename id sku }
      out
        ... on Order { name }
    ");

    Ok(())
}

// `shippingEstimate` in `shipping` requires `weight` from `inventory`, so `shipping` gets called
// again for it with its key `id sku`. The product came from `products`, which has no `sku`, it
// only came in through `catalog` on the way to `shipping`. So the key comes from the call to
// `shipping`, not from `products`, which can't resolve it.
#[test]
fn requires_reenters_with_a_key_its_source_lacks() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ product { shippingEstimate } }");
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-reentry-key-from-elsewhere.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] products        -
      [1] catalog         [0]
      [2] inventory       [0], [1]
      [3] shipping        [0], [1], [2]

    [0] products
      out
        { product { __typename id } }

    [1] catalog   after [0]
      merge
        product
      in
        ... on Product { __typename id }
      out
        ... on Product { sku }

    [2] inventory   after [0], [1]
      merge
        product
      in
        ... on Product { __typename sku }
      out
        ... on Product { weight }

    [3] shipping   after [0], [1], [2]
      merge
        product
      in
        ... on Product { __typename id sku weight }
      out
        ... on Product { shippingEstimate }
    ");

    Ok(())
}

// The same, but `shipping` is also called for `carrier`, so that call stays its own step and the
// key is added to its output. `inventory` then waits for `shipping` too, though `sku` from
// `catalog` is enough for it.
#[test]
fn requires_reenters_with_a_key_its_source_lacks_from_a_call_of_its_own(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ product { carrier shippingEstimate } }");
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-reentry-key-from-elsewhere.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] products        -
      [1] catalog         [0]
      [2] inventory       [0], [1]
      [3] shipping        [0], [1], [2]

    [0] products
      out
        { product { __typename id } }

    [1] catalog   after [0]
      merge
        product
      in
        ... on Product { __typename id }
      out
        ... on Product { sku }

    [2] inventory   after [0], [1]
      merge
        product
      in
        ... on Product { __typename sku }
      out
        ... on Product { weight }

    [3] shipping   after [0], [1], [2]
      merge
        product
      in
        ... on Product { __typename id sku weight }
      out
        ... on Product { carrier shippingEstimate }
    ");

    Ok(())
}

// `shipping` has two keys, `id sku` and `upc`. `products` can't resolve the first one, it has no
// `sku`, but it has `upc`. So `shipping` gets called again with `upc` read from `products`.
#[test]
fn requires_reenters_with_a_key_its_source_has() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ product { shippingEstimate } }");
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-reentry-key-two-keys.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] products        -
      [1] inventory       [0]
      [2] shipping        [0], [1]

    [0] products
      out
        { product { __typename upc } }

    [1] inventory   after [0]
      merge
        product
      in
        ... on Product { __typename upc }
      out
        ... on Product { weight }

    [2] shipping   after [0], [1]
      merge
        product
      in
        ... on Product { __typename upc weight }
      out
        ... on Product { shippingEstimate }
    ");

    Ok(())
}

// `shipping` is keyed by `id sku region`, and no other subgraph has all three: `sku` comes from
// `catalog` and `region` from `regions`. They're all in the response before the call to
// `shipping` though, so `shipping` gets called once, after `inventory`, with what's there.
#[test]
fn requires_reenters_with_a_key_from_more_than_one_subgraph() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ product { carrier shippingEstimate } }");
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-reentry-key-split.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] products        -
      [1] catalog         [0]
      [2] regions         [0]
      [3] inventory       [0], [1]
      [4] shipping        [0], [1], [2], [3]

    [0] products
      out
        { product { __typename id } }

    [1] catalog   after [0]
      merge
        product
      in
        ... on Product { __typename id }
      out
        ... on Product { sku }

    [2] regions   after [0]
      merge
        product
      in
        ... on Product { __typename id }
      out
        ... on Product { region }

    [3] inventory   after [0], [1]
      merge
        product
      in
        ... on Product { __typename sku }
      out
        ... on Product { weight }

    [4] shipping   after [0], [1], [2], [3]
      merge
        product
      in
        ... on Product { __typename id sku region weight }
      out
        ... on Product { carrier shippingEstimate }
    ");

    Ok(())
}

// Like `requires_reenters_with_a_key_its_source_lacks_from_a_call_of_its_own`, with `carrier`
// under `@include`. It still goes to the one call to `shipping`, under its condition.
#[test]
fn requires_reenters_with_a_key_its_source_lacks_next_to_a_conditional_field(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        "query ($a: Boolean!) { product { carrier @include(if: $a) shippingEstimate } }",
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-reentry-key-from-elsewhere.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $a: Boolean!

    fetches
      fetch               after
      [0] products        -
      [1] catalog         [0]
      [2] inventory       [0], [1]
      [3] shipping        [0], [1], [2]

    [0] products
      out
        { product { __typename id } }

    [1] catalog   after [0]
      merge
        product
      in
        ... on Product { __typename id }
      out
        ... on Product { sku }

    [2] inventory   after [0], [1]
      merge
        product
      in
        ... on Product { __typename sku }
      out
        ... on Product { weight }

    [3] shipping   after [0], [1], [2]
      merge
        product
      in
        ... on Product { __typename id sku weight }
      out
        ... on Product { carrier @include(if: $a) shippingEstimate }
      vars
        $a
    ");

    Ok(())
}

#[test]
fn leaf_skips_requires_when_another_subgraph_has_it_plain() -> Result<(), Box<dyn Error>> {
    init_logger();
    // `a` has `shipping` but needs `weight` from `b` for it, `c` has it with nothing needed:
    // going to `c` is one entity call instead of two
    let document = parse_operation(
        r#"
        query {
          products {
            shipping
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-or-plain.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] c               [0]

    [0] a
      out
        { products { __typename id } }

    [1] c   after [0]
      merge
        products.@
      in
        ... on Product { __typename id }
      out
        ... on Product { shipping }
    ");
    Ok(())
}

/// `reviews` needs `username` from `accounts` to resolve `reviewsUrl`. `accounts` hands `username`
/// over next to `sellerRating`, and the seller's `id` with it, so the `reviews` call for `User`
/// reads everything from `accounts` and can share a request with the `reviews` call for `Product`.
/// The next test is the one where the key comes from that other `reviews` call.
#[test]
fn requires_waits_for_the_fetch_with_its_key() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"{ products { reviewCount sellerRating seller { reviewsUrl username } } }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requirement-key-from-another-fetch.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] products        -
      [1] accounts        [0]
      [2] reviews         [0], [1]

    [0] products
      out
        { products { __typename id } }

    [1] accounts   after [0]
      merge
        products.@
      in
        ... on Product { __typename id }
      out
        ... on Product { sellerRating seller { username __typename id } }

    [2] reviews   after [0], [1]
      alias _e0
        merge
          products.@
        in
          ... on Product { __typename id }
        out
          ... on Product { reviewCount }
      alias _e1
        merge
          products.@.seller
        in
          ... on User { __typename id username }
        out
          ... on User { reviewsUrl }
    ");
    Ok(())
}

/// Same as the one above, but `accounts` can't take entity calls for `User`, so `username` for
/// the `@requires` comes from `users` whichever way the seller is reached. Then the seller comes
/// from `reviews`, with its `id`, and `accounts` still covers `username`. The `reviews` call for
/// `User` has to wait for the `reviews` call for `Product`, its key is in that response. In one
/// request with it, the representations would go out without `id`.
#[test]
fn requires_waits_for_the_fetch_with_its_key_from_the_same_subgraph() -> Result<(), Box<dyn Error>>
{
    init_logger();
    let document = parse_operation(
        r#"{ products { reviewCount sellerRating seller { reviewsUrl username } } }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requirement-key-from-another-fetch-no-entity-call.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] products        -
      [1] accounts        [0]
      [2] reviews         [0], [1]

    [0] products
      out
        { products { __typename id } }

    [1] accounts   after [0]
      merge
        products.@
      in
        ... on Product { __typename id }
      out
        ... on Product { sellerRating seller { username __typename id } }

    [2] reviews   after [0], [1]
      alias _e0
        merge
          products.@
        in
          ... on Product { __typename id }
        out
          ... on Product { reviewCount }
      alias _e1
        merge
          products.@.seller
        in
          ... on User { __typename id username }
        out
          ... on User { reviewsUrl }
    ");
    Ok(())
}

/// `u4` requires `u3`, which only `a` has. Getting `u` from `b` means a trip to `a` for `u3`
/// and another to `b` for `u4`. Getting it from `a` reads `u3` right there, a wave less.
#[test]
fn requires_from_subgraph_the_object_comes_from() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          t {
            t1
            u {
              u4
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-from-fetched-subgraph.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] root            -
      [1] a               [0]
      [2] b               [1]

    [0] root
      out
        { t { __typename id } }

    [1] a   after [0]
      merge
        t
      in
        ... on T { __typename id }
      out
        ... on T { u { __typename id u3 } t1 }

    [2] b   after [1]
      merge
        t.u
      in
        ... on U { __typename id u3 }
      out
        ... on U { u4 }
    ");
    Ok(())
}

/// `Order`'s key in orders is `resolvable: false`, so no entity call goes there, and orders
/// can't get the `weight` its `@requires` reads. `total` and `shippingCost` come from pricing,
/// which can, `weight` from shipping first. The planner used to pick orders for them and fail
/// with "Failed to find Satisfiable Key".
#[test]
fn requires_field_in_a_subgraph_without_a_resolvable_key() -> Result<(), Box<dyn Error>> {
    init_logger();
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-in-unenterable-subgraph.supergraph.graphql",
        parse_operation("{ orders { id total shippingCost } }"),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] orders          -
      [1] shipping        [0]
      [2] pricing         [0], [1]

    [0] orders
      out
        { orders { id __typename } }

    [1] shipping   after [0]
      merge
        orders.@
      in
        ... on Order { __typename id }
      out
        ... on Order { weight }

    [2] pricing   after [0], [1]
      merge
        orders.@
      in
        ... on Order { __typename id weight }
      out
        ... on Order { total shippingCost }
    ");

    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-in-unenterable-subgraph.supergraph.graphql",
        parse_operation("{ orders { id shippingCost } }"),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] orders          -
      [1] shipping        [0]
      [2] pricing         [0], [1]

    [0] orders
      out
        { orders { id __typename } }

    [1] shipping   after [0]
      merge
        orders.@
      in
        ... on Order { __typename id }
      out
        ... on Order { weight }

    [2] pricing   after [0], [1]
      merge
        orders.@
      in
        ... on Order { __typename id weight }
      out
        ... on Order { shippingCost }
    ");
    Ok(())
}

// `n` requires `m { id }`, and `m` requires `r { c { id } }`: `r` comes with the parent,
// but `c` only from another subgraph, which has to answer before `m` is asked for
#[test]
fn required_field_whose_own_requires_hop_below_the_parent() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ t { n { x } } }");
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/requires-input-from-requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] c               [0], [1]
      [3] d               [0], [2]

    [0] a
      out
        { t { __typename id r { __typename id } } }

    [1] b   after [0]
      merge
        t.r
      in
        ... on R { __typename id }
      out
        ... on R { c { id } }

    [2] c   after [0], [1]
      merge
        t
      in
        ... on T { __typename id r { c { id } } }
      out
        ... on T { m { id } }

    [3] d   after [0], [2]
      merge
        t
      in
        ... on T { __typename id m { id } }
      out
        ... on T { n { x } }
    ");
    Ok(())
}
