use crate::query_planner::{
    tests::testkit::PlannerOverrideContext,
    tests::testkit::QueryPlannerOptions,
    tests::testkit::{build_query_plan, build_query_plan_with_defaults, init_logger},
    utils::parsing::parse_operation,
};
use std::error::Error;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// https://github.com/graphql-hive/router/issues/1189
///
/// With a variable condition, the fetch is conditional and still contains the selected field.
#[test]
fn issue_1189_variable_skip_is_preserved_in_subgraph_operation() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($v: Boolean!) {
          product @skip(if: $v) {
            price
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
      $v: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { product @skip(if: $v) { price } }
      vars
        $v
    ");

    Ok(())
}

#[test]
fn issue_281_test() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          viewer {
            review {
              ... on AnonymousReview {
                __typename
                product {
                  b
                }
              }
              ... on UserReview {
                __typename
                product {
                  c
                  d
                }
              }
            }
          }
        }

        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/issues/281.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] c               [0], [1]
      [3] d               [0], [1]

    [0] a
      out
        {
          viewer {
            review {
              ... on AnonymousReview { __typename product { ..._s8 } }
              ... on UserReview { __typename product { ..._s8 } }
              __typename
            }
          }
        }
        fragment _s8 on Product { __typename id }

    [1] b   after [0]
      merge
        viewer.review.product
      in
        ... on Product { __typename id }
      out
        ... on Product { b pid }

    [2] c   after [0], [1]
      merge
        viewer.review|[UserReview].product
      in
        ... on Product { __typename pid }
      out
        ... on Product { c }

    [3] d   after [0], [1]
      merge
        viewer.review|[UserReview].product
      in
        ... on Product { __typename pid }
      out
        ... on Product { d }
    ");

    Ok(())
}

#[test]
fn issue_190_test() -> Result<(), Box<dyn Error>> {
    init_logger();

    // Original version
    let document = parse_operation(
        r#"
        query(
          $included: Boolean!
        ) {
          recommender @include(if: $included) {
            id
            results {
              ...Recommendable_Product
              __typename
            }
            __typename
          }
        }

        fragment Recommendable_Product on Product {
          id
        }
      "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/issues/190.supergraph.graphql", document)?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $included: Boolean!

    fetches
      fetch               after
      [0] recommender     -

    [0] recommender
      out
        {
          recommender @include(if: $included) {
            id
            results { ... on Product { id } __typename }
            __typename
          }
        }
      vars
        $included
    ");

    // Without __typename version
    let document = parse_operation(
        r#"
        query(
          $included: Boolean!
        ) {
          recommender @include(if: $included) {
            id
            results {
              ...Recommendable_Product
            }
          }
        }

        fragment Recommendable_Product on Product {
          id
        }
      "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/issues/190.supergraph.graphql", document)?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $included: Boolean!

    fetches
      fetch               after
      [0] recommender     -

    [0] recommender
      out
        { recommender @include(if: $included) { id results { ... on Product { id } __typename } } }
      vars
        $included
    ");

    // Inline fragment version
    let document = parse_operation(
        r#"
        query(
          $included: Boolean!
        ) {
          recommender @include(if: $included) {
            id
            results {
              ... on Product {
                id
              }
            }
          }
        }
      "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/issues/190.supergraph.graphql", document)?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $included: Boolean!

    fetches
      fetch               after
      [0] recommender     -

    [0] recommender
      out
        { recommender @include(if: $included) { id results { ... on Product { id } __typename } } }
      vars
        $included
    ");

    Ok(())
}

#[test]
fn issue_939_test() -> Result<(), Box<dyn Error>> {
    init_logger();

    let named_fragment_document = parse_operation(
        r#"
        query SingleNode($id: ID!) {
          node(id: $id) {
            ... on MyNode {
              content {
                ... on ITextContent {
                  fragments {
                    contentNode {
                      content {
                        ...ITextContentPreview
                      }
                    }
                  }
                }
              }
            }
          }
        }

        fragment ITextContentPreview on ITextContent {
          id
        }
        "#,
    );
    let named_fragment_plan = build_query_plan_with_defaults(
        "fixture/issues/939.supergraph.graphql",
        named_fragment_document,
    )?;

    let inline_fragment_document = parse_operation(
        r#"
        query SingleNode($id: ID!) {
          node(id: $id) {
            ... on MyNode {
              content {
                ... on ITextContent {
                  fragments {
                    contentNode {
                      content {
                        ... on ITextContent {
                          id
                        }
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
    let inline_fragment_plan = build_query_plan_with_defaults(
        "fixture/issues/939.supergraph.graphql",
        inline_fragment_document,
    )?;

    assert_eq!(
        format!("{}", named_fragment_plan),
        format!("{}", inline_fragment_plan)
    );

    insta::assert_snapshot!(format!("{}", inline_fragment_plan), @r"
    variables
      $id: ID!

    fetches
      fetch               after
      [0] content         -

    [0] content
      out
        {
          node(id: $id) {
            ... on MyNode {
              content {
                ... on ITextContent {
                  fragments { contentNode { content { ... on ITextContent { id } __typename } } }
                }
                __typename
              }
            }
            __typename
          }
        }
      vars
        $id
    ");

    Ok(())
}

#[test]
fn experimental_abstract_type_folding_folds_object_fragments_into_interface(
) -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query SingleNode($id: ID!) {
          node(id: $id) {
            ... on MyNode {
              content {
                ... on TextContent {
                  id
                }
                ... on TextGroupContent {
                  id
                }
              }
            }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/issues/939.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $id: ID!

    fetches
      fetch               after
      [0] content         -

    [0] content
      out
        {
          node(id: $id) {
            ... on MyNode {
              content { ... on TextContent { id } ... on TextGroupContent { id } __typename }
            }
            __typename
          }
        }
      vars
        $id
    ");

    let document = parse_operation(
        r#"
        query SingleNode($id: ID!) {
          node(id: $id) {
            ... on MyNode {
              content {
                ... on TextContent {
                  id
                }
                ... on TextGroupContent {
                  id
                }
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan(
        "fixture/issues/939.supergraph.graphql",
        document,
        Default::default(),
        QueryPlannerOptions {
            experimental_abstract_type_folding: true,
            ..Default::default()
        },
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $id: ID!

    fetches
      fetch               after
      [0] content         -

    [0] content
      out
        {
          node(id: $id) {
            ... on MyNode { content { ... on ITextContent { id } __typename } }
            __typename
          }
        }
      vars
        $id
    ");

    Ok(())
}

#[test]
fn issue_965_test() -> Result<(), Box<dyn Error>> {
    init_logger();

    let abstract_named_fragment_document = parse_operation(
        r#"
        query {
          account(id: "a1") {
            ...Test
          }
        }

        fragment Test on Node {
          ... on Node {
            id
          }
          ... on Account {
            username
          }
        }
        "#,
    );
    let abstract_named_fragment_plan = build_query_plan_with_defaults(
        "fixture/tests/corrupted-supergraph-node-id.supergraph.graphql",
        abstract_named_fragment_document,
    )?;

    let concrete_named_fragment_document = parse_operation(
        r#"
        query {
          account(id: "a1") {
            ...Test
          }
        }

        fragment Test on Account {
          ... on Node {
            id
          }
          username
        }
        "#,
    );
    let concrete_named_fragment_plan = build_query_plan_with_defaults(
        "fixture/tests/corrupted-supergraph-node-id.supergraph.graphql",
        concrete_named_fragment_document,
    )?;

    insta::assert_snapshot!(format!("{}", concrete_named_fragment_plan), @r#"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { account(id: "a1") { ... on Node { id } username } }
    "#);

    insta::assert_snapshot!(format!("{}", abstract_named_fragment_plan), @r#"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { account(id: "a1") { ... on Node { id ... on Account { username } } } }
    "#);

    Ok(())
}

#[test]
fn issue_965_mixed_nested_fragments_with_directives_test() -> Result<(), Box<dyn Error>> {
    init_logger();

    let abstract_named_fragment_document = parse_operation(
        r#"
        query($outer: Boolean!, $inner: Boolean!, $skip: Boolean!) {
          account(id: "a1") {
            ...Test
          }
        }

        fragment Test on Node {
          ... on Node @include(if: $outer) {
            ...Inner @include(if: $inner)
          }
          ... on Account @skip(if: $skip) {
            username
          }
        }

        fragment Inner on Node {
          ... {
            id
          }
        }
        "#,
    );
    let abstract_named_fragment_plan = build_query_plan_with_defaults(
        "fixture/tests/corrupted-supergraph-node-id.supergraph.graphql",
        abstract_named_fragment_document,
    )?;

    let concrete_named_fragment_document = parse_operation(
        r#"
        query($outer: Boolean!, $inner: Boolean!, $skip: Boolean!) {
          account(id: "a1") {
            ...Test
          }
        }

        fragment Test on Account {
          ... on Account @include(if: $outer) {
            ...Inner @include(if: $inner)
          }
          ... on Account @skip(if: $skip) {
            username
          }
        }

        fragment Inner on Account {
          id
        }
        "#,
    );
    let concrete_named_fragment_plan = build_query_plan_with_defaults(
        "fixture/tests/corrupted-supergraph-node-id.supergraph.graphql",
        concrete_named_fragment_document,
    )?;

    insta::assert_snapshot!(format!("{}", concrete_named_fragment_plan), @r#"
    variables
      $outer: Boolean!, $inner: Boolean!, $skip: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          account(id: "a1") {
            ... on Account @include(if: $outer) { ... on Account @include(if: $inner) { id } }
            ... on Account @skip(if: $skip) { username }
          }
        }
      vars
        $outer, $inner, $skip
    "#);

    insta::assert_snapshot!(format!("{}", abstract_named_fragment_plan), @r#"
    variables
      $outer: Boolean!, $inner: Boolean!, $skip: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          account(id: "a1") {
            ... on Node {
              ... on Node @include(if: $outer) { ... on Node @include(if: $inner) { id } }
              ... on Account @skip(if: $skip) { username }
            }
          }
        }
      vars
        $outer, $inner, $skip
    "#);

    Ok(())
}

#[test]
fn issue_interface_object_typename() -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        {
          me {
            __typename
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/issues/infinite-typename-interfaceobject.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] s3              -

    [0] s3
      out
        { me { __typename } }
    ");

    Ok(())
}

#[test]
fn recursion_bomb_test() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          list {
            items {
              value
            }
          }
        }
        "#,
    );
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || {
        let ok = build_query_plan_with_defaults(
            "fixture/issues/recursion-bomb.supergraph.graphql",
            document,
        )
        .is_ok();

        let _ = tx.send(ok);
    });

    let ok = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("query planner timed out");

    assert!(ok);

    Ok(())
}

#[test]
fn requires_circular_keys_test() -> Result<(), Box<dyn Error>> {
    init_logger();
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || {
        let queries = [
            r#"
            {
              list {
                items {
                  value
                  valueRequiresObjectFragment
                  valueRequiresInterfaceFragment
                  valueRequiresInlineFragment
                  valueNestedField
                }
              }
            }
            "#,
            r#"
            {
              list {
                taggedItems {
                  ... on Item {
                    valueInterfaceKey
                  }
                }
              }
            }
            "#,
        ];

        let result = queries.iter().try_for_each(|query| {
            let document = parse_operation(query);
            build_query_plan_with_defaults(
                "fixture/issues/requires-circular-keys.supergraph.graphql",
                document,
            )
            .map(|_| ())
            .map_err(|error| error.to_string())
        });

        let _ = tx.send(result);
    });

    let result = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("query planner timed out");

    assert!(result.is_ok(), "{}", result.unwrap_err());

    Ok(())
}

#[test]
fn requires_self_dependency_false_positive() -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        {
          books {
            edition {
              book {
                catalogId
              }
            }
            isRecommended
          }
        }
        "#,
    );

    let plan = build_query_plan_with_defaults(
        "fixture/issues/requires-self-dependency-false-positive.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", plan), @r"
    fetches
      fetch               after
      [0] library         -
      [1] recommender     [0]

    [0] library
      out
        { books { edition { book { catalogId } } __typename edition { isbn book { catalogId } } } }

    [1] recommender   after [0]
      merge
        books.@
      in
        ... on BookListing { __typename edition { isbn } edition { book { catalogId } } }
      out
        ... on BookListing { isRecommended }
    ");

    Ok(())
}

/// https://github.com/graphql-hive/router/issues/1539
///
/// `Order.name @requires(fields: "sku")`, where the `Order` came out of an `_entities` fetch.
/// That same fetch should also ask for `sku`, instead of us going back to `orders` for it.
#[test]
fn issue_1539_requires_after_entity_hop() -> Result<(), Box<dyn Error>> {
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
    let query_plan =
        build_query_plan_with_defaults("fixture/issues/1539.supergraph.graphql", document)?;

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
        ... on User { orders { __typename id sku } }

    [2] catalog   after [1]
      merge
        user.orders.@
      in
        ... on Order { __typename id sku }
      out
        ... on Order { name }
    ");

    Ok(())
}

/// Same as `issue_1539_requires_after_entity_hop`, but the query already asks for `sku`.
#[test]
fn issue_1539_requires_after_entity_hop_with_explicit_requirement() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          user {
            orders {
              sku
              name
            }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/issues/1539.supergraph.graphql", document)?;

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
        ... on User { orders { sku __typename id } }

    [2] catalog   after [1]
      merge
        user.orders.@
      in
        ... on Order { __typename id sku }
      out
        ... on Order { name }
    ");

    Ok(())
}

/// The other half of `issue_1539_requires_after_entity_hop`.
/// Here the parent comes straight from a root field, so there is no entity hop,
/// and `sku` was always added to the fetch that resolves the parent.
#[test]
fn issue_1539_requires_on_root_parent() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          order {
            name
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/issues/1539.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] orders          -
      [1] catalog         [0]

    [0] orders
      out
        { order { __typename id sku } }

    [1] catalog   after [0]
      merge
        order
      in
        ... on Order { __typename id sku }
      out
        ... on Order { name }
    ");

    Ok(())
}

/// The parent entity call and the nested one can be the same type (`Order.related: Order`).
/// This still has to work, and we must not copy the nested call's keys up into the parent,
/// as they belong to a different path.
#[test]
fn issue_1539_requires_on_self_referential_entity() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          order {
            related {
              name
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/issues/1539-self-referential.supergraph.graphql",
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
        { order { __typename id } }

    [1] orders   after [0]
      merge
        order
      in
        ... on Order { __typename id }
      out
        ... on Order { related { __typename id sku } }

    [2] catalog   after [1]
      merge
        order.related
      in
        ... on Order { __typename id sku }
      out
        ... on Order { name }
    ");

    Ok(())
}

/// https://github.com/graphql-hive/router/issues/1308
/// Requirements crossing an entity interface must preserve their concrete type conditions
/// after an additional entity hop.
#[test]
fn issue_1308_requires_through_entity_interface_after_entity_hop() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          cage {
            listings {
              rank
            }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/issues/1308.supergraph.graphql", document)?;
    let query_plan = query_plan.to_string();

    assert!(query_plan.contains("tricks"));
    assert!(query_plan.contains("whiskers"));
    assert!(query_plan.contains("rank"));

    Ok(())
}

/// Reduced from generated fixture #1308, seed 0. The field-level condition reaches a different
/// failure path than the unconditional issue query: planning loses the `Animal` definition while
/// resolving the concrete-type requirements for `rank`.
/// The `search` call for `pet` only needs the `search` call above it, so it goes into that one,
/// under `... on Listing @include(if: $includeRank)`.
#[test]
fn issue_1308_conditional_rank_keeps_concrete_requires_types() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($includeRank: Boolean!) {
          cage {
            listings {
              rank @include(if: $includeRank)
            }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/issues/1308.supergraph.graphql", document)?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $includeRank: Boolean!

    fetches
      fetch               after
      [0] catalog         -
      [1] search          [0]
      [2] catalog         [1]
      [3] ranking         [1], [2]

    [0] catalog
      out
        { cage { __typename id } }

    [1] search   after [0]
      merge
        cage
      in
        ... on Cage { __typename id }
      out
        ... on Cage {
          listings {
            __typename
            ... on Listing @include(if: $includeRank) { __typename id pet { __typename } }
            pet { __typename ... on Dog { __typename id } ... on Cat { __typename id } }
          }
        }
      vars
        $includeRank

    [2] catalog   after [1]
      merge
        cage.listings.@.pet
      in
        ... on Dog { __typename id } ... on Cat { __typename id }
      out
        ... on Dog { ... on Dog @include(if: $includeRank) { tricks } }
        ... on Cat { ... on Cat @include(if: $includeRank) { whiskers } }
      vars
        $includeRank

    [3] ranking   after [1], [2]
      merge
        cage.listings.@
      in
        ... on Listing {
          __typename
          id
          pet { __typename __typename ... on Dog { tricks } ... on Cat { whiskers } }
        }
      out
        ... on Listing { rank @include(if: $includeRank) }
      vars
        $includeRank
    ");

    Ok(())
}

/// https://github.com/graphql-hive/router/issues/1309
/// Requirements through an entity interface must retain concrete-type field conditions.
/// `whiskers` and `tricks` can each come through `Animal`'s key or their own type's key, at
/// the same cost. Both go one way, so `catalog` is called once.
#[test]
fn issue_1309_requires_through_entity_interface() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          listings {
            rank
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/issues/1309.supergraph.graphql", document)?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] search          -
      [1] catalog         [0]
      [2] ranking         [0], [1]

    [0] search
      out
        {
          listings {
            __typename
            id
            pet { __typename ... on Dog { __typename id } ... on Cat { __typename id } }
          }
        }

    [1] catalog   after [0]
      merge
        listings.@.pet
      in
        ... on Dog { __typename id } ... on Cat { __typename id }
      out
        ... on Dog { tricks } ... on Cat { whiskers }

    [2] ranking   after [0], [1]
      merge
        listings.@
      in
        ... on Listing {
          __typename
          id
          pet { __typename __typename ... on Dog { tricks } ... on Cat { whiskers } }
        }
      out
        ... on Listing { rank }
    ");

    Ok(())
}

/// https://github.com/graphql-hive/router/issues/1310
/// A nested `@requires` can depend on fields fetched from separate subgraphs.
#[test]
fn issue_1310_nested_requires_with_multiple_providers() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          pet {
            checkup {
              grade
            }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/issues/1310.supergraph.graphql", document)?;
    let query_plan = query_plan.to_string();

    for expected in ["age", "weight", "fee", "grade"] {
        assert!(
            query_plan.contains(expected),
            "missing {expected}: {query_plan}"
        );
    }

    Ok(())
}

/// https://github.com/graphql-hive/router/issues/1311
/// Same field with different arguments under separate type conditions must not panic or lose
/// either requested value while planning.
#[test]
fn issue_1311_different_arguments_under_type_conditions() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          storefront {
            departments {
              ... on Aquatics {
                photo {
                  thumbnail(width: 100)
                }
              }
              ... on Reptiles {
                photo {
                  thumbnail(width: 200)
                }
              }
            }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/issues/1311.supergraph.graphql", document)?;
    let query_plan = query_plan.to_string();

    assert!(query_plan.contains("thumbnail(width: 100)"));
    assert!(query_plan.contains("thumbnail(width: 200)"));

    Ok(())
}

/// https://github.com/graphql-hive/router/issues/1647
/// `record` and `search` both sit under `@include(if: $withDetails)`, in one `accounts` fetch
/// that runs either way. `invoices` sends `record` on to `billing`, and that call is under the
/// condition. `search` has to keep its `@include`, or `accounts` resolves it when
/// `$withDetails` is false.
#[test]
fn issue_1647_include_on_field_after_conditional_entity_call() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($withDetails: Boolean!, $id: ID! = "", $term: String! = "") {
          record(id: $id) @include(if: $withDetails) {
            ... on User {
              id
              email
              invoices
            }
          }
          listed: catalog {
            search(term: $term, kind: "item", source: "store") @include(if: $withDetails) {
              ... on Item {
                id
                label
              }
            }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/issues/1647.supergraph.graphql", document)?;
    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    variables
      $withDetails: Boolean!, $id: ID! = "", $term: String! = ""

    fetches
      fetch               after
      [0] accounts        -
      [1] billing         [0]

    [0] accounts
      out
        {
          record(id: $id) @include(if: $withDetails) { ... on User { id email __typename } __typename }
          listed: catalog {
            search(term: $term, kind: "item", source: "store") @include(if: $withDetails) {
              ... on Item { id label }
              __typename
            }
          }
        }
      vars
        $withDetails, $id, $term

    [1] billing   after [0]
      merge
        record
      in
        ... on User { __typename id }
      out
        ... on User { invoices }
    "#);

    Ok(())
}

/// Same as above, with the condition on a `... on Query` fragment instead of on `search`.
/// The fragment has to keep its `@include`, or `accounts` resolves `listed` when
/// `$withDetails` is false.
#[test]
fn issue_1647_include_on_fragment_after_conditional_entity_call() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query ($withDetails: Boolean!, $id: ID! = "", $term: String! = "") {
          record(id: $id) @include(if: $withDetails) {
            ... on User {
              id
              email
              invoices
            }
          }
          ... on Query @include(if: $withDetails) {
            listed: catalog {
              search(term: $term, kind: "item", source: "store") {
                ... on Item {
                  id
                  label
                }
              }
            }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/issues/1647.supergraph.graphql", document)?;
    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    variables
      $withDetails: Boolean!, $id: ID! = "", $term: String! = ""

    fetches
      fetch               after
      [0] accounts        -
      [1] billing         [0]

    [0] accounts
      out
        {
          record(id: $id) @include(if: $withDetails) { ... on User { id email __typename } __typename }
          ... on Query @include(if: $withDetails) {
            listed: catalog {
              search(term: $term, kind: "item", source: "store") { ... on Item { id label } __typename }
            }
          }
        }
      vars
        $withDetails, $id, $term

    [1] billing   after [0]
      merge
        record
      in
        ... on User { __typename id }
      out
        ... on User { invoices }
    "#);

    Ok(())
}

/// `nested-field-key` resolves `Item` by `group { tag }`, `source` by `group { id }`. The call
/// for `valueNestedField` goes to `nested-field-key`, so it sends `group { tag }`, not the key
/// of another subgraph.
#[test]
fn requires_sends_the_key_of_its_own_subgraph() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          list {
            items {
              valueNestedField
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/issues/requires-circular-keys.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch                 after
      [0] source            -
      [1] nested-field-key  [0]

    [0] source
      out
        { list { items { __typename group { tag } tag { id } } } }

    [1] nested-field-key   after [0]
      merge
        list.items.@
      in
        ... on Item { __typename group { tag } tag { id } }
      out
        ... on Item { valueNestedField }
    ");

    Ok(())
}

/// `head` resolves `Item` by `code`, `price` requires `weight` from `other`, which takes `id`.
/// `source` holds the items and has `id` too, so it fetches it for the jump to `other`. No call
/// to `head` just for `id`.
#[test]
fn requires_jump_key_comes_from_the_subgraph_holding_the_objects() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          items {
            price
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/issues/requires-jump-to-other-subgraph.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] source          -
      [1] other           [0]
      [2] head            [0], [1]

    [0] source
      out
        { items { __typename code id } }

    [1] other   after [0]
      merge
        items.@
      in
        ... on Item { __typename id }
      out
        ... on Item { weight }

    [2] head   after [0], [1]
      merge
        items.@
      in
        ... on Item { __typename code weight }
      out
        ... on Item { price }
    ");

    Ok(())
}

/// Same as above, but only `head` and `other` have `id`. `source` can't fetch it, so `head` is
/// called for `id` first.
#[test]
fn requires_jump_key_only_in_the_requiring_subgraph() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          items {
            price
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/issues/requires-jump-key-not-held.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] source          -
      [1] head            [0]
      [2] other           [0], [1]
      [3] head            [0], [2]

    [0] source
      out
        { items { __typename code } }

    [1] head   after [0]
      merge
        items.@
      in
        ... on Item { __typename code }
      out
        ... on Item { id }

    [2] other   after [0], [1]
      merge
        items.@
      in
        ... on Item { __typename id }
      out
        ... on Item { weight }

    [3] head   after [0], [2]
      merge
        items.@
      in
        ... on Item { __typename code weight }
      out
        ... on Item { price }
    ");

    Ok(())
}

/// Like above, but `source` only has `id` on `items @provides(fields: "id")`. Its fetch goes
/// through that field, so it fetches `id` for the jump to `other`.
#[test]
fn requires_jump_key_provided_to_the_subgraph_holding_the_objects() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ items { price } }");
    let query_plan = build_query_plan_with_defaults(
        "fixture/issues/requires-jump-key-provided.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] source          -
      [1] other           [0]
      [2] head            [0], [1]

    [0] source
      out
        { items { __typename code id } }

    [1] other   after [0]
      merge
        items.@
      in
        ... on Item { __typename id }
      out
        ... on Item { weight }

    [2] head   after [0], [1]
      merge
        items.@
      in
        ... on Item { __typename code weight }
      out
        ... on Item { price }
    ");

    Ok(())
}

/// `source` takes `id` from `legacy` behind the `id_in_source` label. With the flag on, `source`
/// fetches `id` for the jump to `other`. With it off, `source` doesn't serve `id`, so `head` is
/// called for it.
#[test]
fn requires_jump_key_follows_progressive_override() -> Result<(), Box<dyn Error>> {
    init_logger();
    let plan = |override_context| {
        build_query_plan(
            "fixture/issues/requires-jump-key-overridden.supergraph.graphql",
            parse_operation("{ items { price } }"),
            override_context,
            Default::default(),
        )
    };

    let query_plan = plan(PlannerOverrideContext::from_flag("id_in_source".into()))?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] source          -
      [1] other           [0]
      [2] head            [0], [1]

    [0] source
      out
        { items { __typename code id } }

    [1] other   after [0]
      merge
        items.@
      in
        ... on Item { __typename id }
      out
        ... on Item { weight }

    [2] head   after [0], [1]
      merge
        items.@
      in
        ... on Item { __typename code weight }
      out
        ... on Item { price }
    ");

    let query_plan = plan(PlannerOverrideContext::from_flag("different_flag".into()))?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] source          -
      [1] head            [0]
      [2] other           [0], [1]
      [3] head            [0], [2]

    [0] source
      out
        { items { __typename code } }

    [1] head   after [0]
      merge
        items.@
      in
        ... on Item { __typename code }
      out
        ... on Item { id }

    [2] other   after [0], [1]
      merge
        items.@
      in
        ... on Item { __typename id }
      out
        ... on Item { weight }

    [3] head   after [0], [2]
      merge
        items.@
      in
        ... on Item { __typename code weight }
      out
        ... on Item { price }
    ");

    Ok(())
}

/// fragments fold only when their directives match too
#[test]
fn experimental_abstract_type_folding_keeps_directives() -> Result<(), Box<dyn Error>> {
    init_logger();
    let plan = |query: &str| {
        build_query_plan(
            "fixture/issues/939.supergraph.graphql",
            parse_operation(query),
            Default::default(),
            QueryPlannerOptions {
                experimental_abstract_type_folding: true,
                ..Default::default()
            },
        )
        .map(|p| p.to_string())
    };

    let same = plan(
        r#"
        query ($id: ID!, $full: Boolean!) {
          node(id: $id) {
            ... on MyNode {
              content {
                ... on TextContent @include(if: $full) { id }
                ... on TextGroupContent @include(if: $full) { id }
              }
            }
          }
        }
        "#,
    )?;
    insta::assert_snapshot!(same, @r"
    variables
      $id: ID!, $full: Boolean!

    fetches
      fetch               after
      [0] content         -

    [0] content
      out
        {
          node(id: $id) {
            ... on MyNode { content { ... on ITextContent @include(if: $full) { id } __typename } }
            __typename
          }
        }
      vars
        $id, $full
    ");

    let apart = plan(
        r#"
        query ($id: ID!, $full: Boolean!, $other: Boolean!) {
          node(id: $id) {
            ... on MyNode {
              content {
                ... on TextContent @include(if: $full) { id }
                ... on TextGroupContent @include(if: $other) { id }
              }
            }
          }
        }
        "#,
    )?;
    insta::assert_snapshot!(apart, @r"
    variables
      $id: ID!, $full: Boolean!, $other: Boolean!

    fetches
      fetch               after
      [0] content         -

    [0] content
      out
        {
          node(id: $id) {
            ... on MyNode {
              content {
                ... on TextContent @include(if: $full) { id }
                ... on TextGroupContent @include(if: $other) { id }
                __typename
              }
            }
            __typename
          }
        }
      vars
        $id, $full, $other
    ");
    Ok(())
}

/// `item(id:)` on the root doesn't take the key `item` from a planner-added `item` further
/// down: the `@requires` input merges with the client's own `item`, it isn't fetched twice
#[test]
fn added_field_merges_with_written_one_when_root_has_args() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(r#"{ item(id: 1) { name } product { item { name } price } }"#);
    let query_plan = build_query_plan_with_defaults(
        "fixture/issues/requires-abstract.supergraph.graphql",
        document,
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               -
      [2] b               [0]
      [3] c               [2]
      [4] a               [0], [2], [3]

    [0] a
      out
        { product { __typename id } }

    [1] b
      out
        { item(id: 1) { name __typename } }

    [2] b   after [0]
      merge
        product
      in
        ... on Product { __typename id }
      out
        ... on Product {
          item { name __typename }
          item { name __typename ... on Book { __typename id } }
        }

    [3] c   after [2]
      merge
        product.item
      in
        ... on Book { __typename id }
      out
        ... on Book { isbn }

    [4] a   after [0], [2], [3]
      merge
        product
      in
        ... on Product { __typename id item { __typename name __typename ... on Book { isbn } } }
      out
        ... on Product { price }
    ");
    Ok(())
}

/// `price` needs `item { name }`, where `name` on the `Item` interface isn't `b`'s, but each
/// member's is reachable by its key: `item`'s keys come with the products from `b`, no
/// second `b` fetch for them
#[test]
fn requires_abstract_input_reached_through_members() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(r#"{ products { price } }"#);
    let query_plan = build_query_plan_with_defaults(
        "fixture/issues/requires-abstract-members.supergraph.graphql",
        document,
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -
      [1] c               [0]
      [2] a               [0], [1]

    [0] b
      out
        {
          products {
            __typename
            id
            item { __typename ... on Book { __typename id } ... on Movie { __typename id } }
          }
        }

    [1] c   after [0]
      merge
        products.@.item
      in
        ... on Book { __typename id } ... on Movie { __typename id }
      out
        ... on Book { name } ... on Movie { name }

    [2] a   after [0], [1]
      merge
        products.@
      in
        ... on Product { __typename id item { __typename name } }
      out
        ... on Product { price }
    ");
    Ok(())
}

/// `__typename` on an interface object comes from a subgraph that knows the objects: the one
/// `name` goes to anyway (`c`), not a fetch of its own to `b`
#[test]
fn iobj_typename_goes_with_its_siblings() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(r#"{ node { __typename name } }"#);
    let query_plan = build_query_plan_with_defaults(
        "fixture/issues/iobj-typename.supergraph.graphql",
        document,
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] c               [0]

    [0] a
      out
        { node { __typename id } }

    [1] c   after [0]
      merge
        node
      in
        ... on Node { __typename id }
      out
        ... on Node { __typename name }
    ");
    Ok(())
}

/// `item(id: 1)` under `Shelf` can't share a selection set with the `item` the planner adds
/// under `Product`: that one isn't aliased, it merges with the client's own
#[test]
fn added_field_merges_when_args_are_under_another_type() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document =
        parse_operation(r#"{ shelf { item(id: 1) { name } } product { item { name } price } }"#);
    let query_plan = build_query_plan_with_defaults(
        "fixture/issues/requires-abstract.supergraph.graphql",
        document,
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               -
      [2] b               [0]
      [3] c               [2]
      [4] a               [0], [2], [3]

    [0] a
      out
        { product { __typename id } }

    [1] b
      out
        { shelf { item(id: 1) { name __typename } } }

    [2] b   after [0]
      merge
        product
      in
        ... on Product { __typename id }
      out
        ... on Product {
          item { name __typename }
          item { name __typename ... on Book { __typename id } }
        }

    [3] c   after [2]
      merge
        product.item
      in
        ... on Book { __typename id }
      out
        ... on Book { isbn }

    [4] a   after [0], [2], [3]
      merge
        product
      in
        ... on Product { __typename id item { __typename name __typename ... on Book { isbn } } }
      out
        ... on Product { price }
    ");
    Ok(())
}

/// A type condition on an interface object goes to the subgraph that has the fragment's fields
/// (`b` for `title`), which tells the object type itself: next to `c`, not a wave after it
#[test]
fn iobj_fragment_goes_where_its_fields_are() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(r#"{ node { ... on Post { id title } a1: name } }"#);
    let query_plan = build_query_plan_with_defaults(
        "fixture/issues/iobj-typename.supergraph.graphql",
        document,
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] c               [0]

    [0] a
      out
        { node { __typename id } }

    [1] b   after [0]
      merge
        node
      in
        ... on Node { __typename id }
      out
        ... on Node { ... on Post { id title } __typename }

    [2] c   after [0]
      merge
        node
      in
        ... on Node { __typename id }
      out
        ... on Node { a1: name }
    ");
    Ok(())
}
