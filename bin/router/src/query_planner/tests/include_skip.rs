use crate::query_planner::{
    tests::testkit::{build_query_plan_with_defaults, init_logger},
    utils::parsing::parse_operation,
};
use std::error::Error;

#[test]
fn include_basic_test() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($bool: Boolean) {
          product {
            price
            neverCalledInclude @include(if: $bool)
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-include-skip.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $bool: Boolean

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] c               [0], [1]

    [0] a
      out
        { product { price ... on Product @include(if: $bool) { __typename id price } } }
      vars
        $bool

    [1] b   after [0]
      merge
        product
      in
        ... on Product { __typename id price }
      out
        ... on Product { ... on Product @include(if: $bool) { isExpensive } }
      vars
        $bool

    [2] c   after [0], [1]
      merge
        product
      in
        ... on Product { __typename id isExpensive }
      out
        ... on Product { neverCalledInclude @include(if: $bool) }
      vars
        $bool
    ");

    Ok(())
}

#[test]
fn include_fragment_test() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($bool: Boolean) {
          product {
            price
            ... on Product @include(if: $bool) {
              neverCalledInclude
            }
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-include-skip.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $bool: Boolean

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] c               [0], [1]

    [0] a
      out
        { product { price ... on Product @include(if: $bool) { __typename id price } } }
      vars
        $bool

    [1] b   after [0]
      merge
        product
      in
        ... on Product { __typename id price }
      out
        ... on Product { ... on Product @include(if: $bool) { isExpensive } }
      vars
        $bool

    [2] c   after [0], [1]
      merge
        product
      in
        ... on Product { __typename id isExpensive }
      out
        ... on Product { ... on Product @include(if: $bool) { neverCalledInclude } }
      vars
        $bool
    ");

    Ok(())
}

#[test]
fn skip_basic_test() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($bool: Boolean = false) {
          product {
            price
            skip @skip(if: $bool)
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-include-skip.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $bool: Boolean = false

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] c               [0], [1]

    [0] a
      out
        { product { price ... on Product @skip(if: $bool) { __typename id price } } }
      vars
        $bool

    [1] b   after [0]
      merge
        product
      in
        ... on Product { __typename id price }
      out
        ... on Product { ... on Product @skip(if: $bool) { isExpensive } }
      vars
        $bool

    [2] c   after [0], [1]
      merge
        product
      in
        ... on Product { __typename id isExpensive }
      out
        ... on Product { skip @skip(if: $bool) }
      vars
        $bool
    ");

    Ok(())
}

#[test]
fn skip_and_include_field_condition_test() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($skip: Boolean = false, $include: Boolean = true) {
          product {
            price
            neverCalledInclude @skip(if: $skip) @include(if: $include)
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-include-skip.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $skip: Boolean = false, $include: Boolean = true

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] c               [0], [1]

    [0] a
      out
        {
          product {
            price
            ... on Product @skip(if: $skip) {
              ... on Product @include(if: $include) { __typename id price }
            }
          }
        }
      vars
        $skip, $include

    [1] b   after [0]
      merge
        product
      in
        ... on Product { __typename id price }
      out
        ... on Product {
          ... on Product @skip(if: $skip) { ... on Product @include(if: $include) { isExpensive } }
        }
      vars
        $skip, $include

    [2] c   after [0], [1]
      merge
        product
      in
        ... on Product { __typename id isExpensive }
      out
        ... on Product { neverCalledInclude @skip(if: $skip) @include(if: $include) }
      vars
        $skip, $include
    ");

    Ok(())
}

#[test]
fn skip_and_include_fragment_condition_test() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($skip: Boolean = false, $include: Boolean = true) {
          product {
            price
            ... on Product @skip(if: $skip) @include(if: $include) {
              neverCalledInclude
            }
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-include-skip.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $skip: Boolean = false, $include: Boolean = true

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] c               [0], [1]

    [0] a
      out
        {
          product {
            price
            ... on Product @skip(if: $skip) @include(if: $include) { __typename id price }
          }
        }
      vars
        $skip, $include

    [1] b   after [0]
      merge
        product
      in
        ... on Product { __typename id price }
      out
        ... on Product { ... on Product @skip(if: $skip) @include(if: $include) { isExpensive } }
      vars
        $skip, $include

    [2] c   after [0], [1]
      merge
        product
      in
        ... on Product { __typename id isExpensive }
      out
        ... on Product { ... on Product @skip(if: $skip) @include(if: $include) { neverCalledInclude } }
      vars
        $skip, $include
    ");

    Ok(())
}

#[test]
fn include_at_root_fetch_test() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($bool: Boolean) {
          product {
            id
            price @include(if: $bool)
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-include-skip.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $bool: Boolean

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { product { id price @include(if: $bool) } }
      vars
        $bool
    ");

    Ok(())
}

#[test]
fn include_fragment_at_root_fetch_test() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($bool: Boolean) {
          product {
            id
            ... on Product @include(if: $bool) {
              price
            }
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-include-skip.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $bool: Boolean

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { product { id ... on Product @include(if: $bool) { price } } }
      vars
        $bool
    ");

    Ok(())
}

#[test]
fn include_interface_at_root_fetch_test() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($bool: Boolean) {
          accounts {
            id
            name @include(if: $bool)
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-interface-object.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $bool: Boolean

    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { accounts { id name @include(if: $bool) __typename } }
      vars
        $bool
    ");

    Ok(())
}

#[test]
fn include_interface_fragment_at_root_fetch_test() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($bool: Boolean) {
          accounts {
            id
            ... on Account @include(if: $bool) {
              name
            }
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-interface-object.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $bool: Boolean

    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { accounts { id ... on Account @include(if: $bool) { name } __typename } }
      vars
        $bool
    ");

    Ok(())
}

#[test]
fn include_union_fragment_at_root_fetch_test() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($bool: Boolean) {
          review {
            ... on UserReview @include(if: $bool) {
              product {
                id
              }
            }
            ... on AnonymousReview @include(if: $bool) {
              product {
                id
              }
            }
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/union-overfetching.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $bool: Boolean

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          review {
            ... on UserReview @include(if: $bool) { product { ..._s5 } }
            ... on AnonymousReview @include(if: $bool) { product { ..._s5 } }
            __typename
          }
        }
        fragment _s5 on Product { id }
      vars
        $bool
    ");

    Ok(())
}

#[test]
fn plans_query_with_nested_directive_only_inline_fragments() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        fragment User on User {
          id
          username
          name
        }

        fragment Review on Review {
          id
          body
        }

        fragment Product on Product {
          inStock
          name
          price
          shippingEstimate
          upc
          weight
        }

        query TestQuery($user: Boolean = true, $product: Boolean = true, $reviews: Boolean = true) {
          users {
            ...User
            ... @include(if: $reviews) {
              reviews {
                ...Review
                product {
                  ...Product
                  reviews {
                    ...Review
                    ... @include(if: $user) {
                      author {
                        ...User
                        reviews {
                          ...Review
                          ... @include(if: $product) {
                            product {
                              ...Product
                            }
                          }
                        }
                      }
                    }
                  }
                }
              }
            }
          }
          ... @include(if: $product) {
            topProducts {
              ...Product
              reviews {
                ...Review
                author {
                  ...User
                  ... @include(if: $reviews) {
                    reviews {
                      ...Review
                      product {
                        ...Product
                      }
                    }
                  }
                }
              }
            }
          }
        }
        "#,
    );

    let query_plan =
        build_query_plan_with_defaults("fixture/products-example.supergraph.graphql", document);
    assert!(
        query_plan.is_ok(),
        "expected query planning to succeed, got: {:?}",
        query_plan.err()
    );

    Ok(())
}

#[test]
fn plans_query_with_field_level_include_skip_conditions() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        fragment User on User {
          id
          username
          name
        }

        fragment Review on Review {
          id
          body
        }

        fragment Product on Product {
          inStock
          name
          price
          shippingEstimate
          upc
          weight
        }

        query TestQuery($user: Boolean = true, $product: Boolean = true, $reviews: Boolean = true) {
          users {
            ...User
            reviews @include(if: $reviews) {
              ...Review
              product {
                ...Product
                reviews {
                  ...Review
                  author @include(if: $user) {
                    ...User
                    reviews {
                      ...Review
                      product @include(if: $product) {
                        ...Product
                      }
                    }
                  }
                }
              }
            }
          }
          topProducts @include(if: $product) {
            ...Product
            reviews {
              ...Review
              author {
                ...User
                reviews @include(if: $reviews) {
                  ...Review
                  product {
                    ...Product
                  }
                }
              }
            }
          }
        }
        "#,
    );

    let query_plan =
        build_query_plan_with_defaults("fixture/products-example.supergraph.graphql", document);
    assert!(
        query_plan.is_ok(),
        "expected query planning to succeed, got: {:?}",
        query_plan.err()
    );

    Ok(())
}

#[test]
fn qp_include_field_level() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($bool: Boolean) {
          product {
            price # graph A
            name @include(if: $bool) # graph B
            isCheap # graph B
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-include-skip.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $bool: Boolean

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { product { price ... on Product @include(if: $bool) { __typename id price } __typename id } }
      vars
        $bool

    [1] b   after [0]
      merge
        product
      in
        ... on Product { __typename id price price }
      out
        ... on Product { name @include(if: $bool) isCheap }
      vars
        $bool
    ");
    Ok(())
}

#[test]
fn qp_include_field_level_unconditional_before_conditional() -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query ($bool: Boolean) {
          product {
            price # graph A
            isCheap # graph B - requires `price`
            name @include(if: $bool) # graph B - requires `price`
          }
        }
      "#,
    );

    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-include-skip.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $bool: Boolean

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { product { price __typename id ... on Product @include(if: $bool) { __typename id price } } }
      vars
        $bool

    [1] b   after [0]
      merge
        product
      in
        ... on Product { __typename id price price }
      out
        ... on Product { isCheap name @include(if: $bool) }
      vars
        $bool
    ");

    Ok(())
}

#[test]
fn qp_include_field_level_all_merged_fields_conditional() -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query ($bool: Boolean) {
          product {
            price # graph A
            name @include(if: $bool) # graph B - requires `price`
            isCheap @include(if: $bool) # graph B - requires `price`
          }
        }
      "#,
    );

    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-include-skip.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $bool: Boolean

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { product { price ... on Product @include(if: $bool) { __typename id price } } }
      vars
        $bool

    [1] b   after [0]
      merge
        product
      in
        ... on Product { __typename id price price }
      out
        ... on Product { name @include(if: $bool) isCheap @include(if: $bool) }
      vars
        $bool
    ");

    Ok(())
}

#[test]
fn qp_skip_field_level() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($bool: Boolean) {
          product {
            price # graph A
            name @skip(if: $bool) # graph B - requires `price`
            isCheap # graph B - requires `price`
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-include-skip.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $bool: Boolean

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { product { price ... on Product @skip(if: $bool) { __typename id price } __typename id } }
      vars
        $bool

    [1] b   after [0]
      merge
        product
      in
        ... on Product { __typename id price price }
      out
        ... on Product { name @skip(if: $bool) isCheap }
      vars
        $bool
    ");
    Ok(())
}

#[test]
fn qp_skip_field_level_unconditional_before_conditional() -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query ($bool: Boolean) {
          product {
            price # graph A
            isCheap # graph B - requires `price`
            name @skip(if: $bool) # graph B - requires `price`
          }
        }
      "#,
    );

    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-include-skip.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $bool: Boolean

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { product { price __typename id ... on Product @skip(if: $bool) { __typename id price } } }
      vars
        $bool

    [1] b   after [0]
      merge
        product
      in
        ... on Product { __typename id price price }
      out
        ... on Product { isCheap name @skip(if: $bool) }
      vars
        $bool
    ");

    Ok(())
}

#[test]
fn qp_skip_field_level_all_merged_fields_conditional() -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query ($bool: Boolean) {
          product {
            price # graph A
            name @skip(if: $bool) # graph B - requires `price`
            isCheap @skip(if: $bool) # graph B - requires `price`
          }
        }
      "#,
    );

    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-include-skip.supergraph.graphql",
        document,
    )?;
    let printed = format!("{}", query_plan);

    insta::assert_snapshot!(printed, @r"
    variables
      $bool: Boolean

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { product { price ... on Product @skip(if: $bool) { __typename id price } } }
      vars
        $bool

    [1] b   after [0]
      merge
        product
      in
        ... on Product { __typename id price price }
      out
        ... on Product { name @skip(if: $bool) isCheap @skip(if: $bool) }
      vars
        $bool
    ");

    Ok(())
}

#[test]
fn qp_skip_and_include_field_level_all_merged_fields_conditional() -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query ($skip: Boolean, $include: Boolean) {
          product {
            price # graph A
            name @skip(if: $skip) @include(if: $include) # graph B - requires `price`
            isCheap @skip(if: $skip) @include(if: $include) # graph B - requires `price`
          }
        }
      "#,
    );

    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-include-skip.supergraph.graphql",
        document,
    )?;
    let printed = format!("{}", query_plan);

    insta::assert_snapshot!(printed, @r"
    variables
      $skip: Boolean, $include: Boolean

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        {
          product {
            price
            ... on Product @skip(if: $skip) {
              ... on Product @include(if: $include) { __typename id price }
            }
          }
        }
      vars
        $skip, $include

    [1] b   after [0]
      merge
        product
      in
        ... on Product { __typename id price price }
      out
        ... on Product {
          name @skip(if: $skip) @include(if: $include)
          isCheap @skip(if: $skip) @include(if: $include)
        }
      vars
        $skip, $include
    ");

    Ok(())
}

#[test]
fn qp_mixed_include_skip_field_level_keeps_conditions_scoped() -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query ($include: Boolean, $skip: Boolean) {
          product {
            price # graph A
            name @include(if: $include) # graph B - requires `price`
            isCheap @skip(if: $skip) # graph B - requires `price`
          }
        }
      "#,
    );

    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-include-skip.supergraph.graphql",
        document,
    )?;
    let printed = format!("{}", query_plan);

    insta::assert_snapshot!(printed, @r"
    variables
      $include: Boolean, $skip: Boolean

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        {
          product {
            price
            ... on Product @include(if: $include) { __typename id price }
            ... on Product @skip(if: $skip) { __typename id price }
          }
        }
      vars
        $include, $skip

    [1] b   after [0]
      merge
        product
      in
        ... on Product { __typename id price price }
      out
        ... on Product { name @include(if: $include) isCheap @skip(if: $skip) }
      vars
        $include, $skip
    ");

    Ok(())
}

#[test]
fn qp_nested_include_skip_conditions_in_complex_products_query() -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query ($reviews: Boolean, $skipAuthor: Boolean, $nestedReviews: Boolean, $product: Boolean) {
          topProducts {
            name
            reviews @include(if: $reviews) {
              body
              author @skip(if: $skipAuthor) {
                name
                reviews @include(if: $nestedReviews) {
                  body
                  product @include(if: $product) {
                    name
                    shippingEstimate
                  }
                }
              }
            }
          }
        }
      "#,
    );

    let query_plan =
        build_query_plan_with_defaults("fixture/products-example.supergraph.graphql", document)?;
    let printed = format!("{}", query_plan);

    insta::assert_snapshot!(printed, @r"
    variables
      $reviews: Boolean, $skipAuthor: Boolean, $nestedReviews: Boolean, $product: Boolean

    fetches
      fetch               after
      [0] products        -
      [1] reviews         [0]
      [2] accounts        [1]
      [3] products        [1]
      [4] inventory       [1], [3]

    [0] products
      out
        { topProducts { name __typename upc } }

    [1] reviews   after [0]
      merge
        topProducts.@
      in
        ... on Product { __typename upc }
      out
        ... on Product {
          reviews @include(if: $reviews) {
            body
            author @skip(if: $skipAuthor) {
              reviews @include(if: $nestedReviews) {
                body
                product @include(if: $product) { __typename upc }
              }
              __typename
              id
            }
          }
        }
      vars
        $reviews, $skipAuthor, $nestedReviews, $product

    [2] accounts   after [1]
      merge
        topProducts.@.reviews.@.author
      in
        ... on User { __typename id }
      out
        ... on User { ... on User @include(if: $reviews) { name } }
      vars
        $reviews

    [3] products   after [1]
      merge
        topProducts.@.reviews.@.author.reviews.@.product
      in
        ... on Product { __typename upc }
      out
        ... on Product {
          ... on Product @include(if: $reviews) {
            ... on Product @include(if: $nestedReviews) { name price weight }
          }
        }
      vars
        $reviews, $nestedReviews

    [4] inventory   after [1], [3]
      merge
        topProducts.@.reviews.@.author.reviews.@.product
      in
        ... on Product { __typename upc price weight }
      out
        ... on Product {
          ... on Product @include(if: $reviews) {
            ... on Product @include(if: $nestedReviews) { shippingEstimate }
          }
        }
      vars
        $reviews, $nestedReviews
    ");

    Ok(())
}

#[test]
fn qp_abstract_interface_mixed_conditions_stay_scoped() -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query ($showReviews: Boolean, $hideSku: Boolean) {
          products {
            id
            sku @skip(if: $hideSku)
            reviewsCount @include(if: $showReviews)
            ... on Book @include(if: $showReviews) {
              title
            }
            ... on Magazine @skip(if: $hideSku) {
              title
            }
          }
        }
      "#,
    );

    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/abstract-types.supergraph.graphql",
        document,
    )?;
    let printed = format!("{}", query_plan);

    insta::assert_snapshot!(printed, @r"
    variables
      $showReviews: Boolean, $hideSku: Boolean

    fetches
      fetch               after
      [0] products        -
      [1] books           [0]
      [2] magazines       [0]
      [3] reviews         [0]

    [0] products
      out
        {
          products {
            id
            sku @skip(if: $hideSku)
            ... on Book @include(if: $showReviews) { __typename id }
            ... on Magazine @skip(if: $hideSku) { __typename id }
            __typename
            ... on Book { __typename id }
            ... on Magazine { __typename id }
          }
        }
      vars
        $showReviews, $hideSku

    [1] books   after [0]
      merge
        products.@
      in
        ... on Book { __typename id }
      out
        ... on Book { ... on Book @include(if: $showReviews) { title } }
      vars
        $showReviews

    [2] magazines   after [0]
      merge
        products.@
      in
        ... on Magazine { __typename id }
      out
        ... on Magazine { ... on Magazine @skip(if: $hideSku) { title } }
      vars
        $hideSku

    [3] reviews   after [0]
      merge
        products.@
      in
        ... on Book { __typename id } ... on Magazine { __typename id }
      out
        ... on Book { reviewsCount @include(if: $showReviews) }
        ... on Magazine { reviewsCount @include(if: $showReviews) }
      vars
        $showReviews
    ");

    Ok(())
}

#[test]
fn qp_abstract_interface_shared_condition_can_skip_remote_fetch() -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query ($showReviews: Boolean) {
          products {
            id
            reviewsCount @include(if: $showReviews)
            reviewsScore @include(if: $showReviews)
          }
        }
      "#,
    );

    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/abstract-types.supergraph.graphql",
        document,
    )?;
    let printed = format!("{}", query_plan);

    insta::assert_snapshot!(printed, @r"
    variables
      $showReviews: Boolean

    fetches
      fetch               after
      [0] products        -
      [1] reviews         [0]

    [0] products
      out
        { products { id __typename ... on Book { __typename id } ... on Magazine { __typename id } } }

    [1] reviews   after [0]
      merge
        products.@
      in
        ... on Book { __typename id } ... on Magazine { __typename id }
      out
        ... on Book { reviewsCount @include(if: $showReviews) reviewsScore @include(if: $showReviews) }
        ... on Magazine {
          reviewsCount @include(if: $showReviews)
          reviewsScore @include(if: $showReviews)
        }
      vars
        $showReviews
    ");

    Ok(())
}

#[test]
fn qp_abstract_union_member_conditions_stay_scoped() -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query ($showUserReview: Boolean, $hideAnonymousReview: Boolean) {
          review {
            ... on UserReview @include(if: $showUserReview) {
              product {
                b
              }
            }
            ... on AnonymousReview @skip(if: $hideAnonymousReview) {
              product {
                c
              }
            }
          }
        }
      "#,
    );

    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/union-overfetching.supergraph.graphql",
        document,
    )?;
    let printed = format!("{}", query_plan);

    insta::assert_snapshot!(printed, @r"
    variables
      $showUserReview: Boolean, $hideAnonymousReview: Boolean

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] c               [0]

    [0] a
      out
        {
          review {
            ... on UserReview @include(if: $showUserReview) { product { ..._s5 } }
            ... on AnonymousReview @skip(if: $hideAnonymousReview) { product { ..._s5 } }
            __typename
          }
        }
        fragment _s5 on Product { __typename id }
      vars
        $showUserReview, $hideAnonymousReview

    [1] b   after [0]
      merge
        review|[UserReview].product
      in
        ... on Product { __typename id }
      out
        ... on Product { ... on Product @include(if: $showUserReview) { b } }
      vars
        $showUserReview

    [2] c   after [0]
      merge
        review|[AnonymousReview].product
      in
        ... on Product { __typename id }
      out
        ... on Product { ... on Product @skip(if: $hideAnonymousReview) { c } }
      vars
        $hideAnonymousReview
    ");

    Ok(())
}

/// Reduced from generated `override_requires` seed 33 (and `interface-object-with-requires`
/// seed 110). Both `@requires` fields send entity calls whose paths go through
/// `... on Query @include(if: $x)`. Merging the first one into the root fetch lifted that
/// condition to the whole fetch and dropped the fragment, so the second one had no path left to
/// land on.
#[test]
fn conditional_root_fragment_survives_merges() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($x: Boolean!) {
          ... on Query @include(if: $x) {
            userInB {
              aName
              cName
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/override_requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $x: Boolean!

    fetches
      fetch               after
      [0] b               -
      [1] a               [0]
      [2] c               [0]

    [0] b
      out
        { ... on Query @include(if: $x) { userInB { __typename id name } } }
      vars
        $x

    [1] a   after [0]
      merge
        userInB
      in
        ... on User { __typename id name }
      out
        ... on User { ... on User @include(if: $x) { aName } }
      vars
        $x

    [2] c   after [0]
      merge
        userInB
      in
        ... on User { __typename id name }
      out
        ... on User { ... on User @include(if: $x) { cName } }
      vars
        $x
    ");

    Ok(())
}

/// The `b` call for `name` sits under two fragments, `@include(if: $a)` and `@include(if: $b)`,
/// so it has to be skipped unless both are true.
#[test]
fn entity_call_under_nested_conditional_fragments() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($a: Boolean!, $b: Boolean!) {
          userInA {
            id
            ... on User @include(if: $a) {
              ... on User @include(if: $b) {
                name
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/override_requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{query_plan}"), @r"
    variables
      $a: Boolean!, $b: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        {
          userInA { id ... on User @include(if: $a) { ... on User @include(if: $b) { __typename id } } }
        }
      vars
        $a, $b

    [1] b   after [0]
      merge
        userInA
      in
        ... on User { __typename id }
      out
        ... on User { ... on User @include(if: $a) { ... on User @include(if: $b) { name } } }
      vars
        $a, $b
    ");

    Ok(())
}

/// `notes` and `price` are in `... on Product @include(if: $a)`, and `reviews` only sends the
/// `__typename` that the `products` call needs when `$a` is true. `price` has its own condition
/// too, so it gets its own call, and batching the two calls into one used to drop `$a`.
#[test]
fn batched_entity_calls_keep_the_condition_of_their_fragment() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($a: Boolean!, $b: Boolean!) {
          users {
            reviews {
              product {
                upc
                ... on Product @include(if: $a) {
                  notes
                  price @include(if: $b)
                }
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults("../../bench/supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{query_plan}"), @r"
    variables
      $a: Boolean!, $b: Boolean!

    fetches
      fetch               after
      [0] accounts        -
      [1] reviews         [0]
      [2] products        [1]

    [0] accounts
      out
        { users { __typename id } }

    [1] reviews   after [0]
      merge
        users.@
      in
        ... on User { __typename id }
      out
        ... on User { reviews { product { upc ... on Product @include(if: $a) { __typename upc } } } }
      vars
        $a

    [2] products   after [1]
      merge
        users.@.reviews.@.product
      in
        ... on Product { __typename upc }
      out
        ... on Product { ... on Product @include(if: $a) { notes price @include(if: $b) } }
      vars
        $a, $b
    ");

    Ok(())
}

/// `orders` comes under `$a` and under `$c` both. The `name` call has its own `$b` and was planned
/// under `$a` too: with `$a` off the orders still come from the `$c` branch, so it needs both.
/// The `weight` it requires is fetched for that branch as well.
#[test]
fn condition_kept_when_another_branch_fetches_the_same_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query($a: Boolean!, $b: Boolean!, $c: Boolean!) {
          user {
            orders @include(if: $a) {
              ... on Order @include(if: $b) {
                name
              }
            }
            ... @skip(if: $c) {
              orders {
                weight
              }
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
      $a: Boolean!, $b: Boolean!, $c: Boolean!

    fetches
      fetch               after
      [0] users           -
      [1] orders          [0]
      [2] catalog         [1]
      [3] orders          [1], [2]

    [0] users
      out
        { user { ... on User @skip(if: $c) { __typename id } __typename id } }
      vars
        $c

    [1] orders   after [0]
      merge
        user
      in
        ... on User { __typename id }
      out
        ... on User {
          orders @include(if: $a) { ... on Order @include(if: $b) { __typename id sku } }
          ... on User @skip(if: $c) { orders { __typename id } }
        }
      vars
        $a, $b, $c

    [2] catalog   after [1]
      merge
        user.orders.@
      in
        ... on Order { __typename id }
      out
        ... on Order {
          ... on Order @include(if: $a) { ... on Order @include(if: $b) { weight } }
          ... on Order @skip(if: $c) { weight }
        }
      vars
        $a, $b, $c

    [3] orders   after [1], [2]
      merge
        user.orders.@
      in
        ... on Order { __typename id sku weight }
      out
        ... on Order { ... on Order @include(if: $a) { ... on Order @include(if: $b) { name } } }
      vars
        $a, $b
    ");

    Ok(())
}

/// `orders` is asked twice, once under `@include(if: $a)`. With `$a` off, the unconditional one
/// still has the orders, so the calls for `name` need `$a` as well as their own `$b`.
#[test]
fn field_condition_kept_when_the_field_is_also_unconditional() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query($a: Boolean!, $b: Boolean!) {
          user {
            orders {
              id
            }
            orders @include(if: $a) {
              ... on Order @include(if: $b) {
                name
              }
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
      $a: Boolean!, $b: Boolean!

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
        ... on User {
          orders { id }
          orders @include(if: $a) { ... on Order @include(if: $b) { __typename id sku } }
        }
      vars
        $a, $b

    [2] catalog   after [1]
      merge
        user.orders.@
      in
        ... on Order { __typename id }
      out
        ... on Order { ... on Order @include(if: $a) { ... on Order @include(if: $b) { weight } } }
      vars
        $a, $b

    [3] orders   after [1], [2]
      merge
        user.orders.@
      in
        ... on Order { __typename id sku weight }
      out
        ... on Order { ... on Order @include(if: $a) { ... on Order @include(if: $b) { name } } }
      vars
        $a, $b
    ");
    Ok(())
}

/// The fetch below `@skip(if: $c) @include(if: $d)` was planned under `$a` and `$b` too. `$a`
/// sits on `anotherUsers` and the list has no spot for `$b`, it still has to wrap the fetch.
#[test]
fn condition_with_no_spot_on_the_path_still_wraps_the_fetch() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($a: Boolean!, $b: Boolean!, $c: Boolean!, $d: Boolean!) {
          anotherUsers @skip(if: $a) {
            ... @skip(if: $b) {
              ... @skip(if: $c) @include(if: $d) {
                __typename
              }
            }
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-interface-object.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $a: Boolean!, $b: Boolean!, $c: Boolean!, $d: Boolean!

    fetches
      fetch               after
      [0] b               -
      [1] a               [0]

    [0] b
      out
        {
          anotherUsers @skip(if: $a) {
            ... on NodeWithName @skip(if: $b) {
              ... on NodeWithName @skip(if: $c) @include(if: $d) { __typename id }
            }
            __typename
          }
        }
      vars
        $a, $b, $c, $d

    [1] a   after [0]
      merge
        anotherUsers.@
      in
        ... on NodeWithName { __typename id }
      out
        ... on NodeWithName {
          ... on NodeWithName @skip(if: $b) {
            ... on NodeWithName @skip(if: $c) @include(if: $d) { __typename }
          }
        }
      vars
        $b, $c, $d
    ");

    Ok(())
}

/// `F` is spread under `@include(if: $x)` and wraps a `... on Dog @skip(if: $y)`. `tricks` needs
/// both, the spread's `$x` can't get lost on the way.
#[test]
fn spread_condition_kept_around_same_type_fragment_with_its_own() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query($x: Boolean!, $y: Boolean!) {
          listings {
            pet {
              ...F @include(if: $x)
            }
          }
        }

        fragment F on Dog {
          ... on Dog @skip(if: $y) {
            tricks
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/issues/1309.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $x: Boolean!, $y: Boolean!

    fetches
      fetch               after
      [0] search          -
      [1] catalog         [0]

    [0] search
      out
        {
          listings {
            pet {
              ... on Dog @include(if: $x) { ... on Dog @skip(if: $y) { __typename id } }
              __typename
            }
          }
        }
      vars
        $x, $y

    [1] catalog   after [0]
      merge
        listings.@.pet
      in
        ... on Dog { __typename id }
      out
        ... on Dog { ... on Dog @include(if: $x) { ... on Dog @skip(if: $y) { tricks } } }
      vars
        $x, $y
    ");

    // The same with a field: `name` has `$y` and needs `$x` too
    let document = parse_operation(
        r#"
        query($x: Boolean!, $y: Boolean!) {
          listings {
            pet {
              ... on Dog @include(if: $x) {
                name @skip(if: $y)
              }
            }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/issues/1309.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $x: Boolean!, $y: Boolean!

    fetches
      fetch               after
      [0] search          -
      [1] catalog         [0]

    [0] search
      out
        { listings { pet { ... on Dog @include(if: $x) { __typename id } __typename } } }
      vars
        $x

    [1] catalog   after [0]
      merge
        listings.@.pet
      in
        ... on Dog { __typename id }
      out
        ... on Dog { ... on Dog @include(if: $x) { name @skip(if: $y) } }
      vars
        $x, $y
    ");
    Ok(())
}

/// `tricks` sits under two `@include`s, which no single field can carry, so the entity call needs
/// both. Same with three levels of fragments, each one adds its condition.
#[test]
fn entity_call_under_nested_fragments_needs_every_condition() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query($x: Boolean!, $z: Boolean!) {
          listings {
            pet {
              ... on Dog @include(if: $x) {
                ... on Dog @include(if: $z) {
                  tricks
                }
              }
            }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/issues/1309.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $x: Boolean!, $z: Boolean!

    fetches
      fetch               after
      [0] search          -
      [1] catalog         [0]

    [0] search
      out
        {
          listings {
            pet {
              ... on Dog @include(if: $x) { ... on Dog @include(if: $z) { __typename id } }
              __typename
            }
          }
        }
      vars
        $x, $z

    [1] catalog   after [0]
      merge
        listings.@.pet
      in
        ... on Dog { __typename id }
      out
        ... on Dog { ... on Dog @include(if: $x) { ... on Dog @include(if: $z) { tricks } } }
      vars
        $x, $z
    ");

    let document = parse_operation(
        r#"
        query($x: Boolean!, $y: Boolean!, $z: Boolean!) {
          listings {
            pet {
              ... on Dog @include(if: $x) {
                ... on Dog @skip(if: $y) {
                  ... on Dog @include(if: $z) {
                    name
                  }
                }
              }
            }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/issues/1309.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $x: Boolean!, $y: Boolean!, $z: Boolean!

    fetches
      fetch               after
      [0] search          -
      [1] catalog         [0]

    [0] search
      out
        {
          listings {
            pet {
              ... on Dog @include(if: $x) {
                ... on Dog @skip(if: $y) { ... on Dog @include(if: $z) { __typename id } }
              }
              __typename
            }
          }
        }
      vars
        $x, $y, $z

    [1] catalog   after [0]
      merge
        listings.@.pet
      in
        ... on Dog { __typename id }
      out
        ... on Dog {
          ... on Dog @include(if: $x) {
            ... on Dog @skip(if: $y) { ... on Dog @include(if: $z) { name } }
          }
        }
      vars
        $x, $y, $z
    ");
    Ok(())
}

/// The Book and Magazine calls below `similar|[Book].reviews` get batched. `[Book]` is about
/// `similar`, not about the products, so `$a` has to gate the Magazines too.
#[test]
fn condition_kept_on_every_type_of_a_batched_call_under_a_type_condition(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query($a: Boolean!) {
          similar(id: "x") {
            reviews @include(if: $a) {
              product {
                delivery {
                  fastestDelivery
                }
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/abstract-types.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    variables
      $a: Boolean!

    fetches
      fetch               after
      [0] products        -
      [1] reviews         [0]
      [2] products        [1]
      [3] inventory       [1], [2]

    [0] products
      out
        {
          similar(id: "x") {
            __typename
            ... on Book { __typename id }
            ... on Magazine { __typename id }
          }
        }

    [1] reviews   after [0]
      merge
        similar.@
      in
        ... on Book { __typename id } ... on Magazine { __typename id }
      out
        ... on Book { reviews @include(if: $a) { ..._s12 } }
        ... on Magazine { reviews @include(if: $a) { ..._s12 } }
        fragment _s12 on Review {
          product { __typename ... on Book { __typename id } ... on Magazine { __typename id } }
        }
      vars
        $a

    [2] products   after [1]
      merge
        similar.@.reviews.@.product
      in
        ... on Book { __typename id } ... on Magazine { __typename id }
      out
        ... on Book { dimensions { size weight } } ... on Magazine { dimensions { size weight } }

    [3] inventory   after [1], [2]
      merge
        similar.@.reviews.@.product
      in
        ... on Book { __typename id dimensions { size weight } }
        ... on Magazine { __typename id dimensions { size weight } }
      out
        ... on Book { delivery { ..._s31 } } ... on Magazine { delivery { ..._s31 } }
        fragment _s31 on DeliveryEstimates { fastestDelivery }
    "#);

    Ok(())
}

/// `... on Animal` on an `Animal` doesn't narrow anything, its condition goes onto `... on Dog`.
/// Otherwise the Dogs at `pet|[Animal]|[Dog]` and at `pet|[Dog]` are looked up twice.
#[test]
fn condition_on_a_fragment_of_the_same_type_goes_to_its_fragments() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query($x: Boolean!) {
          listings {
            pet {
              ... on Animal @include(if: $x) {
                ... on Dog {
                  tricks
                }
              }
              ... on Dog {
                name
              }
            }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/issues/1309.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $x: Boolean!

    fetches
      fetch               after
      [0] search          -
      [1] catalog         [0]

    [0] search
      out
        {
          listings {
            pet {
              ... on Animal @include(if: $x) { ... on Dog { __typename id } }
              ... on Dog { __typename id }
              __typename
            }
          }
        }
      vars
        $x

    [1] catalog   after [0]
      merge
        listings.@.pet
      in
        ... on Dog { __typename id }
      out
        ... on Dog { ... on Dog @include(if: $x) { tricks } name }
      vars
        $x
    ");

    Ok(())
}

#[test]
fn fetch_that_never_runs_is_left_out() -> Result<(), Box<dyn Error>> {
    init_logger();
    // `reviews` needs `$a` to be true and false at once
    let document = parse_operation(
        r#"
        query ($a: Boolean!) {
          me {
            name
            ... @skip(if: $a) {
              ... @include(if: $a) {
                reviews {
                  body
                }
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults("../../bench/supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{query_plan}"), @r"
    variables
      $a: Boolean!

    fetches
      fetch               after
      [0] accounts        -
      [1] reviews         [0]

    [0] accounts
      out
        { me { name ... on User @skip(if: $a) { ... on User @include(if: $a) { __typename id } } } }
      vars
        $a

    [1] reviews   after [0]
      merge
        me
      in
        ... on User { __typename id }
      out
        ... on User { ... on User @skip(if: $a) { ... on User @include(if: $a) { reviews { body } } } }
      vars
        $a
    ");

    Ok(())
}

#[test]
fn plan_is_empty_when_no_fetch_ever_runs() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($a: Boolean!) {
          me @include(if: $a) @skip(if: $a) {
            name
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults("../../bench/supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{query_plan}"), @r"
    fetches
      none
    ");

    Ok(())
}

/// `results` once on its own and once under `$a` with `... on Product { id }`. The projection
/// picks the `id` of a `Product` by `__typename`, so the subgraph has to send it with `$a` off
/// too, not only under the condition. The `results` that's always there when `recommender` is
/// gets it, the one under `$b` doesn't need it too.
#[test]
fn abstract_field_selected_again_under_a_condition_asks_for_its_typename(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query($a: Boolean!, $b: Boolean!, $c: Boolean!) {
          recommender @include(if: $c) {
            results @include(if: $b) { id }
            results { id }
            results @include(if: $a) { ... on Product { id } }
          }
        }
      "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/issues/190.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $a: Boolean!, $b: Boolean!, $c: Boolean!

    fetches
      fetch               after
      [0] recommender     -

    [0] recommender
      out
        {
          recommender @include(if: $c) {
            results @include(if: $b) { ..._s4 }
            results { ..._s4 }
            results @include(if: $a) { ... on Product { id } __typename }
          }
        }
        fragment _s4 on Recommendable { id __typename }
      vars
        $a, $b, $c
    ");

    Ok(())
}

#[test]
fn abstract_field_selected_again_under_a_condition_in_an_entity_call_asks_for_its_typename(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query($a: Boolean!) {
          books {
            reviews { product { id } }
            reviews @include(if: $a) { product { ... on Book { id } } }
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/abstract-types.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $a: Boolean!

    fetches
      fetch               after
      [0] books           -
      [1] reviews         [0]

    [0] books
      out
        { books { __typename id } }

    [1] reviews   after [0]
      merge
        books.@
      in
        ... on Book { __typename id }
      out
        ... on Book {
          reviews { product { id __typename } }
          reviews @include(if: $a) { product { ... on Book { id } __typename } }
        }
      vars
        $a
    ");

    Ok(())
}

/// `first` also comes in without `@skip`, so the `Product` objects are there either way and the
/// `price` call for `a` merges into the one for `price`. The merged call still has to keep `a`
/// under `$skip`, it can't count on the step above for it anymore.
#[test]
fn merged_entity_call_keeps_the_condition_above_it() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($skip: Boolean!, $include: Boolean!) {
          topProducts {
            first { price { price } }
            first @skip(if: $skip) { price @include(if: $include) { a: price } }
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/products-list-first-only-in-list.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $skip: Boolean!, $include: Boolean!

    fetches
      fetch               after
      [0] products        -
      [1] link            [0]
      [2] list            [0], [1]
      [3] products        [2]
      [4] price           [2], [3]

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
        ... on ProductList { first { ..._s15 } first @skip(if: $skip) { ..._s15 } }
        fragment _s15 on Product { __typename id pid }
      vars
        $skip

    [3] products   after [2]
      merge
        topProducts.first
      in
        ... on Product { __typename id }
      out
        ... on Product { category { id tag } }

    [4] price   after [2], [3]
      merge
        topProducts.first
      in
        ... on Product { __typename id pid category { id tag } }
      out
        ... on Product {
          price { price }
          ... on Product @skip(if: $skip) { price @include(if: $include) { a: price } }
        }
      vars
        $skip, $include
    ");

    Ok(())
}

/// `u` comes in either way, so `x` and `y` share a call to `b`. But `y` needs `w` from `c`, and
/// that's only fetched when `$skip` is false. The shared call can't send `w` then, it'd go out as
/// `null` for a field nobody asked for, so `y` gets its own call.
#[test]
fn merged_entity_call_reads_only_what_both_sides_have() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($skip: Boolean!, $include: Boolean!) {
          t {
            u { x @include(if: $include) }
            u @skip(if: $skip) { y @include(if: $include) }
          }
        }
      "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/skipped-branch-requires.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $skip: Boolean!, $include: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] l               [0]
      [2] c               [1]
      [3] b               [1], [2]

    [0] a
      out
        { t { __typename id } }

    [1] l   after [0]
      merge
        t
      in
        ... on T { __typename id }
      out
        ... on T {
          u { __typename id }
          u @skip(if: $skip) { __typename ... on U @include(if: $include) { __typename id } }
        }
      vars
        $skip, $include

    [2] c   after [1]
      merge
        t.u
      in
        ... on U { __typename id }
      out
        ... on U { ... on U @skip(if: $skip) { ... on U @include(if: $include) { w } } }
      vars
        $skip, $include

    [3] b   after [1], [2]
      alias _e0
        merge
          t.u
        in
          ... on U { __typename id }
        out
          ... on U { x @include(if: $include) }
      alias _e1
        merge
          t.u
        in
          ... on U { __typename id w }
        out
          ... on U { ... on U @skip(if: $skip) { y @include(if: $include) } }
      vars
        $skip, $include
    ");

    Ok(())
}
