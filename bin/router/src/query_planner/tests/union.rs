use crate::query_planner::{
    tests::testkit::{build_query_plan_with_defaults, init_logger},
    utils::parsing::parse_operation,
};
use std::error::Error;

// TODO: add a test that involves an entity call to fetch non-local fields from Book and Movie
//       to test how `... on X` affects the FetchGraph and FlattenNode.
#[test]
fn union_member_resolvable() -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query {
          media {
            ... on Book {
              title
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/union-intersection.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { title } __typename } }
    ");

    Ok(())
}

#[test]
fn union_member_unresolvable() -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query {
          media {
            ... on Movie {
              title
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/union-intersection.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { media { ... on Movie { title } __typename } }
    ");

    Ok(())
}

#[test]
fn union_member_mix() -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query {
          media {
            __typename
            ... on Book {
              title
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/union-intersection.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { __typename ... on Book { title } } }
    ");

    Ok(())
}

#[test]
fn union_member_entity_call() -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query {
          aMedia {
            __typename
            ... on Book {
              title
              aTitle
              bTitle
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/union-intersection.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { aMedia { __typename ... on Book { title aTitle __typename id } } }

    [1] b   after [0]
      merge
        aMedia
      in
        ... on Book { __typename id }
      out
        ... on Book { bTitle }
    ");

    Ok(())
}

#[test]
fn union_member_entity_call_many_local() -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query {
          viewer {
            song {
              __typename
              ... on Song {
                title
                aTitle
              }
              ... on Movie {
                title
                bTitle
              }
              ... on Book {
                title
                aTitle
                bTitle
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/union-intersection.supergraph.graphql",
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
          viewer {
            song { __typename ... on Song { title aTitle } ... on Book { title aTitle __typename id } }
          }
        }

    [1] b   after [0]
      merge
        viewer.song
      in
        ... on Book { __typename id }
      out
        ... on Book { bTitle }
    ");

    Ok(())
}

#[test]
fn union_member_entity_call_many() -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query {
          viewer {
            media {
              __typename
              ... on Song {
                title
                aTitle
              }
              ... on Movie {
                title
                bTitle
              }
              ... on Book {
                title
                aTitle
                bTitle
              }
            }
            book {
              __typename
              ... on Song {
                title
                aTitle
              }
              ... on Movie {
                title
                bTitle
              }
              ... on Book {
                title
                aTitle
                bTitle
              }
            }
            song {
              __typename
              ... on Song {
                title
                aTitle
              }
              ... on Movie {
                title
                bTitle
              }
              ... on Book {
                title
                aTitle
                bTitle
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/union-intersection.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { viewer { media { ..._s2 } book { ..._s2 } song { ..._s2 } } }
        fragment _s2 on ViewerMedia {
          __typename
          ... on Song { title aTitle }
          ... on Book { title aTitle __typename id }
        }

    [1] b   after [0]
      merge
        viewer.media
        viewer.book
        viewer.song
      in
        ... on Book { __typename id }
      out
        ... on Book { bTitle }
    ");

    Ok(())
}

// Related: https://github.com/graphql-hive/router/issues/1098
// Related: https://github.com/graphql-hive/federation-gateway-audit/pull/347
#[test]
fn partial_union_member_only_in_one_subgraph() -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query {
          getResponse {
            message
            actions {
              __typename
              ... on Alpha {
                id
                value
              }
              ... on Beta {
                id
                name
                details
              }
              ... on Gamma {
                id
                label
              }
            }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/partial-union.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          getResponse {
            message
            actions {
              __typename
              ... on Alpha { id value }
              ... on Beta { id name details }
              ... on Gamma { id label }
            }
          }
        }
    ");

    Ok(())
}

// Related: https://github.com/graphql-hive/federation-gateway-audit/pull/347
#[test]
fn partial_union_members_missing_from_other_subgraph_only() -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query {
          getResponse {
            actions {
              __typename
              ... on Beta {
                name
              }
              ... on Gamma {
                label
              }
            }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/partial-union.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { getResponse { actions { __typename ... on Beta { name } ... on Gamma { label } } } }
    ");

    Ok(())
}

#[test]
fn nested_partial_union_entity_representable_a_path_keeps_only_common_members(
) -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query {
          rootA {
            wrapper {
              actions {
                __typename
                ... on Common {
                  label
                }
                ... on OnlyA {
                  a
                }
                ... on OnlyB {
                  b
                }
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/partial-union-complex.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { rootA { wrapper { actions { __typename ... on Common { label } ... on OnlyA { a } } } } }
    ");

    Ok(())
}

#[test]
fn nested_partial_union_entity_representable_b_path_keeps_only_common_members(
) -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query {
          rootB {
            wrapper {
              actions {
                __typename
                ... on Common {
                  label
                }
                ... on OnlyA {
                  a
                }
                ... on OnlyB {
                  b
                }
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/partial-union-complex.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { rootB { wrapper { actions { __typename ... on Common { label } ... on OnlyB { b } } } } }
    ");

    Ok(())
}

#[test]
fn nested_partial_union_missing_member_from_pinned_path_falls_back_to_typename(
) -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query {
          rootA {
            wrapper {
              actions {
                __typename
                ... on OnlyB {
                  b
                }
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/partial-union-complex.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { rootA { wrapper { actions { __typename } } } }
    ");

    Ok(())
}

#[test]
fn nested_partial_union_ambiguous_shareable_path_keeps_only_common_members(
) -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query {
          shared {
            wrapper {
              actions {
                __typename
                ... on Common {
                  label
                }
                ... on OnlyA {
                  a
                }
                ... on OnlyB {
                  b
                }
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/partial-union-complex.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { shared { wrapper { actions { __typename ... on Common { label } ... on OnlyA { a } } } } }
    ");

    Ok(())
}

#[test]
fn nested_partial_union_uses_members_from_subgraph_reached_by_entity_move(
) -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query {
          rootA {
            bWrapper {
              actions {
                __typename
                ... on Common {
                  label
                }
                ... on OnlyA {
                  a
                }
                ... on OnlyB {
                  b
                }
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/partial-union-complex.supergraph.graphql",
        document,
    )?;
    let query_plan = format!("{}", query_plan);

    // bWrapper forces an entity move from Container/a to Container/b before resolving actions,
    // so Action must be narrowed to B's local members and keep OnlyB while dropping OnlyA.
    assert!(query_plan.contains("... on OnlyB"));
    assert!(!query_plan.contains("... on OnlyA"));

    insta::assert_snapshot!(query_plan, @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { rootA { __typename id } }

    [1] b   after [0]
      merge
        rootA
      in
        ... on Container { __typename id }
      out
        ... on Container {
          bWrapper { actions { __typename ... on Common { label } ... on OnlyB { b } } }
        }
    ");

    Ok(())
}

#[test]
fn union_overfetching_test() -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        query {
          review {
            ... on AnonymousReview {
              product {
                b
              }
            }
            ... on UserReview {
              product {
                c
                d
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
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] c               [0]
      [3] d               [0]

    [0] a
      out
        {
          review {
            ... on AnonymousReview { product { ..._s5 } }
            ... on UserReview { product { ..._s5 } }
            __typename
          }
        }
        fragment _s5 on Product { __typename id }

    [1] b   after [0]
      merge
        review|[AnonymousReview].product
      in
        ... on Product { __typename id }
      out
        ... on Product { b }

    [2] c   after [0]
      merge
        review|[UserReview].product
      in
        ... on Product { __typename id }
      out
        ... on Product { c }

    [3] d   after [0]
      merge
        review|[UserReview].product
      in
        ... on Product { __typename id }
      out
        ... on Product { d }
    ");

    Ok(())
}

#[test]
fn union_list_test() -> Result<(), Box<dyn Error>> {
    init_logger();

    let document = parse_operation(
        r#"
        {
          orders {
            ... on OrdersPageConnections {
              items {
                id
                items {
                  ... on PaperBook {
                    product {
                      id
                      name
                      slug
                    }
                  }
                  ... on DigitalBook {
                    product {
                      id
                      name
                      slug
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
        build_query_plan_with_defaults("fixture/tests/union-list.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        {
          orders {
            ... on OrdersPageConnections {
              items {
                id
                items {
                  ... on PaperBook { product { ..._s11 } }
                  ... on DigitalBook { product { ..._s11 } }
                  __typename
                }
              }
            }
            __typename
          }
        }
        fragment _s11 on Product { id __typename }

    [1] b   after [0]
      merge
        orders|[OrdersPageConnections].items.@.items.@|[PaperBook].product
      in
        ... on Product { __typename id }
      out
        ... on Product { name slug }
    ");

    Ok(())
}

/// `components` points at one `Component` node per member. A conditional `... on Component`
/// stays on each of them, with the condition, and every member still asks only for its own
/// entity field.
#[test]
fn conditional_union_type_condition_on_its_own_field_include_mixed_members(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query($v: Boolean!) {
          card {
            components {
              ... on Component @include(if: $v) {
                __typename
                ... on ComponentA { product { id a } }
                ... on ComponentC { product { id c } }
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/union-member-entity-fields.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] card            -
      [1] product         [0]

    [0] card
      out
        {
          card {
            components {
              ... on Component @include(if: $v) {
                __typename
                ... on ComponentA { product { ..._s9 } }
                ... on ComponentC { product { ..._s9 } }
              }
              __typename
            }
          }
        }
        fragment _s9 on Product { id __typename }
      vars
        $v

    [1] product   after [0]
      alias _e0
        merge
          card.components.@|[ComponentA].product
        in
          ... on Product { __typename id }
        out
          ... on Product { ... on Product @include(if: $v) { a } }
      alias _e1
        merge
          card.components.@|[ComponentC].product
        in
          ... on Product { __typename id }
        out
          ... on Product { ... on Product @include(if: $v) { c } }
      vars
        $v
    ");

    Ok(())
}

/// The same with the members asking for the same fields, so `ComponentA` and `ComponentC` are
/// planned once, for `ComponentA` with `ComponentC` too. The wrapper's selfie edge comes after
/// the `components` field, and every member still gets its `product`.
#[test]
fn conditional_union_type_condition_on_its_own_field_include_grouped_members(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query($v: Boolean!) {
          card {
            components {
              ... on Component @include(if: $v) {
                __typename
                ... on ComponentA { product { id a } }
                ... on ComponentC { product { id a } }
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/union-member-entity-fields.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] card            -
      [1] product         [0]

    [0] card
      out
        {
          card {
            components {
              ... on Component @include(if: $v) {
                __typename
                ... on ComponentA { product { ..._s9 } }
                ... on ComponentC { product { ..._s9 } }
              }
              __typename
            }
          }
        }
        fragment _s9 on Product { id __typename }
      vars
        $v

    [1] product   after [0]
      merge
        card.components.@.product
      in
        ... on Product { __typename id }
      out
        ... on Product { ... on Product @include(if: $v) { a } }
      vars
        $v
    ");

    Ok(())
}

/// The review's operation: conditions on the union and on a member inside it.
#[test]
fn conditional_member_inside_a_conditional_union_type_condition() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query($a: Boolean!, $b: Boolean!) {
          card {
            components {
              ... on Component @skip(if: $a) {
                ... on ComponentC @skip(if: $b) {
                  product { b }
                }
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/union-member-entity-fields.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $a: Boolean!, $b: Boolean!

    fetches
      fetch               after
      [0] card            -
      [1] product         [0]

    [0] card
      out
        {
          card {
            components {
              ... on Component @skip(if: $a) {
                ... on ComponentC @skip(if: $b) { product { __typename id } }
              }
              __typename
            }
          }
        }
      vars
        $a, $b

    [1] product   after [0]
      merge
        card.components.@|[ComponentC].product
      in
        ... on Product { __typename id }
      out
        ... on Product { ... on Product @skip(if: $a) { ... on Product @skip(if: $b) { b } } }
      vars
        $a, $b
    ");

    Ok(())
}

/// `a`'s `actions` has only `Common`, the condition doesn't let `OnlyA` or `OnlyB` back in.
#[test]
fn conditional_union_type_condition_keeps_only_common_members() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query($v: Boolean!) {
          rootA {
            wrapper {
              actions {
                ... on Action @skip(if: $v) {
                  __typename
                  ... on Common {
                    label
                  }
                  ... on OnlyA {
                    a
                  }
                  ... on OnlyB {
                    b
                  }
                }
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/partial-union-complex.supergraph.graphql",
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
        {
          rootA {
            wrapper {
              actions {
                ... on Action @skip(if: $v) { __typename ... on Common { label } ... on OnlyA { a } }
                __typename
              }
            }
          }
        }
      vars
        $v
    ");

    Ok(())
}

/// Each union member asks for its own field of the same `Product` entity. One entity call for all
/// of them would ask every product for `a`, `b` and `c`, whatever member it sits under, see #1732.
#[test]
fn union_members_ask_only_for_their_own_entity_fields() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        {
          card {
            components {
              __typename
              ... on ComponentA { product { id a } }
              ... on ComponentB { product { id b } }
              ... on ComponentC { product { id c } }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/union-member-entity-fields.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] card            -
      [1] product         [0]

    [0] card
      out
        {
          card {
            components {
              __typename
              ... on ComponentA { product { ..._s8 } }
              ... on ComponentB { product { ..._s8 } }
              ... on ComponentC { product { ..._s8 } }
            }
          }
        }
        fragment _s8 on Product { id __typename }

    [1] product   after [0]
      alias _e0
        merge
          card.components.@|[ComponentA].product
        in
          ... on Product { __typename id }
        out
          ... on Product { a }
      alias _e1
        merge
          card.components.@|[ComponentB].product
        in
          ... on Product { __typename id }
        out
          ... on Product { b }
      alias _e2
        merge
          card.components.@|[ComponentC].product
        in
          ... on Product { __typename id }
        out
          ... on Product { c }
    ");

    Ok(())
}

/// Book and Movie have the same key and `title`, but `b` only resolves Book by key and `c`
/// only Movie. The fragments can't be planned once for both: each type goes to its own.
#[test]
fn fragments_on_types_resolvable_in_other_subgraphs_stay_apart() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ media { ... on Book { title } ... on Movie { title } } }");
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/group-key-resolvable.supergraph.graphql",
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
        { media { ... on Book { __typename id } ... on Movie { __typename id } __typename } }

    [1] b   after [0]
      merge
        media.@
      in
        ... on Book { __typename id }
      out
        ... on Book { title }

    [2] c   after [0]
      merge
        media.@
      in
        ... on Movie { __typename id }
      out
        ... on Movie { title }
    ");

    Ok(())
}

/// Book and Movie are both keyed by `details { code }`, but `s` hands over `code` only
/// through `Book.details`. A Movie's `code` comes from `o`, with or without the Book
/// fragment next to it.
#[test]
fn fragments_on_types_that_get_their_key_another_way_stay_apart() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation("{ media { ... on Book { title } ... on Movie { title } } }");
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/group-key-route.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] s               -
      [1] o               [0]
      [2] t               [0], [1]

    [0] s
      out
        {
          media {
            ... on Book { __typename details { __typename id } }
            ... on Movie { __typename details { __typename id } }
            __typename
          }
        }

    [1] o   after [0]
      merge
        media.@.details
      in
        ... on Details { __typename id }
      out
        ... on Details { code }

    [2] t   after [0], [1]
      merge
        media.@
      in
        ... on Book { __typename details { code } } ... on Movie { __typename details { code } }
      out
        ... on Book { title } ... on Movie { title }
    ");

    Ok(())
}

/// `media` returns `[Book]` in a and `[Media]` in b. `Book` and `Movie` plan the same way, so
/// their fragments are planned once, for `Book` with `Movie` too. A path that's at `Book`
/// already, through a, goes straight to `title`, but one through b is at `Media` and still
/// takes `... on Book`, and `Movie` with it: `Movie`'s `title` has nowhere else to go.
#[test]
fn fragment_planned_for_several_types_keeps_them_on_a_path_at_its_type(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let supergraph = r#"
        enum join__Graph {
            A @join__graph(name: "a", url: "")
            B @join__graph(name: "b", url: "")
        }
        type Query @join__type(graph: A) @join__type(graph: B) {
            media: [Media] @join__field(graph: A, type: "[Book]") @join__field(graph: B, type: "[Media]")
        }
        union Media @join__type(graph: B) @join__unionMember(graph: B, member: "Book") @join__unionMember(graph: B, member: "Movie") = Book | Movie
        type Book @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
            id: ID!
            title: String
            pages: Int
        }
        type Movie @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
            id: ID!
            title: String
            length: Int
        }
    "#;
    let query_plan = crate::query_planner::tests::testkit::build_query_plan_from_sdl(
        supergraph,
        parse_operation("{ media { ... on Book { title } ... on Movie { title } } }"),
        Default::default(),
        Default::default(),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { media { ... on Book { title } ... on Movie { title } __typename } }
    ");

    // the same with one object, not a list: a's `media` is a `Book`
    let query_plan = crate::query_planner::tests::testkit::build_query_plan_from_sdl(
        &supergraph
            .replace(r#"type: "[Book]""#, r#"type: "Book""#)
            .replace(r#"type: "[Media]""#, r#"type: "Media""#)
            .replace("media: [Media]", "media: Media"),
        parse_operation("{ media { ... on Book { title } ... on Movie { title } } }"),
        Default::default(),
        Default::default(),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { media { ... on Book { title } ... on Movie { title } __typename } }
    ");

    // `Movie` written first: the fragment is planned for `Movie`, with `Book` too, and no
    // path leads to `Movie`. Each still takes `Book`, a's is at it already.
    let query_plan = crate::query_planner::tests::testkit::build_query_plan_from_sdl(
        supergraph,
        parse_operation("{ media { ... on Movie { title } ... on Book { title } } }"),
        Default::default(),
        Default::default(),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { media { ... on Movie { title } ... on Book { title } __typename } }
    ");

    let query_plan = crate::query_planner::tests::testkit::build_query_plan_from_sdl(
        supergraph,
        parse_operation("{ media { ... on Movie { title length } ... on Book { title pages } } }"),
        Default::default(),
        Default::default(),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { media { ... on Movie { title length } ... on Book { title pages } __typename } }
    ");

    Ok(())
}

/// `r` is `[XY]` on `T1` and `[XYZ]` on `T2`. The calls for the `child` under `X` and `Y` are
/// batched for `T1` and `T2`, and `X` and `Y` are every type of `T1`'s `r`, not of `T2`'s: the
/// `[X|Y]` stays, or the call for them would also take a `Z`'s `child`, with the other currency.
#[test]
fn several_type_condition_kept_when_the_field_type_differs_per_type() -> Result<(), Box<dyn Error>>
{
    init_logger();
    let document = parse_operation(
        r#"
        {
          a {
            ... on T1 {
              r {
                ... on X { child { price(currency: "USD") } }
                ... on Y { child { price(currency: "USD") } }
              }
            }
            ... on T2 {
              r {
                ... on X { child { price(currency: "USD") } }
                ... on Y { child { price(currency: "USD") } }
                ... on Z { child { price(currency: "EUR") } }
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/several-type-parent-field-types.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r#"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        {
          a {
            ... on T1 { r { ... on X { child { ..._s8 } } ... on Y { child { ..._s8 } } __typename } }
            ... on T2 {
              r {
                ... on X { child { ..._s8 } }
                ... on Y { child { ..._s8 } }
                ... on Z { child { ..._s8 } }
                __typename
              }
            }
            __typename
          }
        }
        fragment _s8 on Child { __typename id }

    [1] b   after [0]
      alias _e0
        merge
          a.@|[T1].r.@|[X].child
          a.@|[T1].r.@|[Y].child
          a.@|[T2].r.@|[X].child
          a.@|[T2].r.@|[Y].child
        in
          ... on Child { __typename id }
        out
          ... on Child { price(currency: "USD") }
      alias _e1
        merge
          a.@|[T2].r.@|[Z].child
        in
          ... on Child { __typename id }
        out
          ... on Child { price(currency: "EUR") }
    "#);

    Ok(())
}

/// `media` is a union of `Book` and `Movie` in a and `[Book]` in b. Only `Book` is kept, the
/// member both return, so `Movie` gets no fields whichever fragment comes first, grouped or not.
#[test]
fn union_field_narrowed_in_a_subgraph_keeps_the_shared_member_in_any_order(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let plans: Vec<String> = [
        "{ media { ... on Book { title } ... on Movie { title } } }",
        "{ media { ... on Movie { title } ... on Book { title } } }",
        "{ media { ... on Book { title pages } ... on Movie { title length } } }",
        "{ media { ... on Movie { title length } ... on Book { title pages } } }",
    ]
    .iter()
    .map(|operation| {
        let query_plan = build_query_plan_with_defaults(
            "fixture/tests/union-field-narrowed-wide-first.supergraph.graphql",
            parse_operation(operation),
        )?;
        Ok(format!("{operation}\n{query_plan}"))
    })
    .collect::<Result<_, Box<dyn Error>>>()?;
    insta::assert_snapshot!(plans.join("\n"), @r"
    { media { ... on Book { title } ... on Movie { title } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { title } ... on Movie { title } __typename } }

    { media { ... on Movie { title } ... on Book { title } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Movie { title } ... on Book { title } __typename } }

    { media { ... on Book { title pages } ... on Movie { title length } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Book { title pages } ... on Movie { title length } __typename } }

    { media { ... on Movie { title length } ... on Book { title pages } } }
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { media { ... on Movie { title length } ... on Book { title pages } __typename } }
    ");
    Ok(())
}

/// `media` is `[Media]` in one subgraph and `[Book]` in the other, which has no `Media` union.
/// A fetch there can't take `... on Media @include(if: $v)`, so the condition goes on `Book`,
/// the one member the field holds there, and from there on `Book`'s fields. On the second
/// fixture the subgraph that sorts first wins the tie, both plans read the same fields.
#[test]
fn conditional_fragment_on_a_union_in_a_subgraph_without_it() -> Result<(), Box<dyn Error>> {
    use super::interface::plans_under_both_namings;

    init_logger();
    let mut plans = vec!["# narrowed-union-entity".to_string()];
    plans.extend(plans_under_both_namings(
        "narrowed-union-entity",
        &["query($v: Boolean!) { shelf { media { ... on Media @include(if: $v) { __typename ... on Book { id title } ... on Movie { id title } } } } }"],
    )?);
    plans.push("# union-field-narrowed-wide-first".to_string());
    plans.extend(plans_under_both_namings(
        "union-field-narrowed-wide-first",
        &["query($v: Boolean!) { media { ... on Media @include(if: $v) { __typename ... on Book { id title } ... on Movie { id title } } } }"],
    )?);
    insta::assert_snapshot!(plans.join("\n"), @r"
    # narrowed-union-entity
    query($v: Boolean!) { shelf { media { ... on Media @include(if: $v) { __typename ... on Book { id title } ... on Movie { id title } } } } }
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          shelf {
            media { ... on Book { ... on Book @include(if: $v) { __typename id title } __typename } }
          }
        }
      vars
        $v

    # union-field-narrowed-wide-first
    query($v: Boolean!) { media { ... on Media @include(if: $v) { __typename ... on Book { id title } ... on Movie { id title } } } }
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          media {
            ... on Media @include(if: $v) {
              __typename
              ... on Book { id title }
              ... on Movie { id title }
            }
            __typename
          }
        }
      vars
        $v
    ");

    Ok(())
}
