use crate::query_planner::{
    tests::testkit::{build_query_plan_with_defaults, init_logger},
    utils::parsing::parse_operation,
};
use std::error::Error;

#[test]
fn simple_provides() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          products {
            reviews {
              author {
                username
              }
            }
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/simple-provides.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] products        -
      [1] reviews         [0]

    [0] products
      out
        { products { __typename upc } }

    [1] reviews   after [0]
      merge
        products.@
      in
        ... on Product { __typename upc }
      out
        ... on Product { reviews { author { username } } }
    ");

    Ok(())
}

#[test]
fn nested_provides() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          products {
            id
            categories {
              id
              name
            }
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/nested-provides.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] category        -

    [0] category
      out
        { products { id categories { id name } } }
    ");

    Ok(())
}

#[test]
fn provides_on_union() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          media {
            ... on Book {
              id
              title
            }
            ... on Movie {
              id
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/provides-on-union.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { media { ... on Book { id title } ... on Movie { id } __typename } }
    ");

    let document = parse_operation(
        r#"
        query {
          media {
            ... on Book {
              id
              title
            }
            ... on Movie {
              id
              title
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/provides-on-union.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -
      [1] c               [0]

    [0] b
      out
        { media { ... on Book { id title } ... on Movie { id __typename } __typename } }

    [1] c   after [0]
      merge
        media.@
      in
        ... on Movie { __typename id }
      out
        ... on Movie { title }
    ");

    Ok(())
}

#[test]
fn provides_on_interface_1_test() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
          query {
            media {
              id
              animals {
                id
                name
              }
            }
          }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/provides-on-interface.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { media { id animals { id name __typename } __typename } }
    ");

    Ok(())
}

// https://github.com/graphql-hive/router/issues/1455
#[test]
fn provides_fieldset_with_typename() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          holder {
            item {
              __typename
              label
            }
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/provides-typename.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] provider        -

    [0] provider
      out
        { holder { item { __typename label } } }
    ");
    Ok(())
}

/// `media` is `@external` in the provider, so its union node only exists for the `@provides`
/// and gets its `__typename` from the plain union node.
#[test]
fn provides_external_union_field_with_typename() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          holder {
            media {
              __typename
              ... on Book {
                title
              }
            }
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/provides-typename-union.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] provider        -

    [0] provider
      out
        { holder { media { __typename ... on Book { title } } } }
    ");
    Ok(())
}

#[test]
fn provides_fieldset_with_nested_typename() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          holder {
            item {
              __typename
              nested {
                __typename
                label
              }
            }
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/provides-typename-nested.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] provider        -

    [0] provider
      out
        { holder { item { __typename nested { __typename label } } } }
    ");
    Ok(())
}

#[test]
fn provides_fieldset_with_typename_on_list() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          holder {
            items {
              __typename
              label
            }
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/provides-typename-list.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] provider        -

    [0] provider
      out
        { holder { items { __typename label } } }
    ");
    Ok(())
}

#[test]
fn provides_fieldset_with_typename_on_interface() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
        query {
          book {
            animals {
              __typename
              ... on Dog {
                __typename
                name
              }
            }
          }
        }"#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/provides-typename-interface.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { book { animals { __typename ... on Dog { __typename name } } } }
    ");
    Ok(())
}

#[test]
fn provides_on_interface_2_test() -> Result<(), Box<dyn Error>> {
    init_logger();
    let document = parse_operation(
        r#"
          query {
            media {
              id
              animals {
                id
                name
                ... on Cat {
                  age
                }
              }
            }
          }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/provides-on-interface.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] b               -
      [1] c               [0]

    [0] b
      out
        { media { id animals { id name ... on Cat { __typename id } __typename } __typename } }

    [1] c   after [0]
      merge
        media.animals.@
      in
        ... on Cat { __typename id }
      out
        ... on Cat { age }
    ");

    Ok(())
}

/// `item` is `Media` in the supergraph and `Book` in a, where there's no `Media`. a's provides
/// reads `item { title }` on `Book`, the planner used to look for `Media` in a and panic while
/// building, for every operation on that supergraph.
#[test]
fn provides_through_a_field_narrowed_in_that_subgraph() -> Result<(), Box<dyn Error>> {
    init_logger();
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/provides-narrowed-nested.supergraph.graphql",
        parse_operation("{ shelf { item { title } } }"),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { shelf { item { ... on Book { title __typename } } } }
    ");
    Ok(())
}

/// A provided field missing from the subgraph's type gets an alias, and so does a field under
/// it: `Print.x` and `Film.x` can't share a key. Both have to make it into the fetch, and the
/// client's keys have to come back for both, the outer one first.
#[test]
fn provided_field_missing_from_the_subgraph_and_a_field_under_it_get_aliases(
) -> Result<(), Box<dyn Error>> {
    init_logger();
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/provides-missing-external-entry.supergraph.graphql",
        parse_operation(
            "{ media { ... on Book { extras { ... on Print { x } } } ... on Movie { extras { ... on Print { x } ... on Film { x } } } } }",
        ),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] shelf           -

    [0] shelf
      out
        {
          media {
            ... on Book { extras { ... on Print { x } __typename } }
            ... on Movie { extras { ... on Print { x } ... on Film { x__Film: x } __typename } }
            __typename
          }
        }
    ");

    Ok(())
}

/// `shelf` provides `title` of `Book` (`String`) and `Movie` (`String!`) through `media`. The
/// fixture is the one Apollo composes, minus `shelf`'s `external: true` entry on `Movie.title`,
/// so the planner only has the supergraph's `Movie.title: String` to go on. That type says
/// nothing about what `shelf` declares: the second `title` gets an alias, so the operation stays
/// valid in `shelf`, and the client still gets `title`.
#[test]
fn provided_field_missing_from_the_subgraph_gets_an_alias() -> Result<(), Box<dyn Error>> {
    init_logger();
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/provides-missing-external-entry.supergraph.graphql",
        parse_operation("{ media { ... on Book { title } ... on Movie { title } } }"),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] shelf           -

    [0] shelf
      out
        { media { ... on Book { title } ... on Movie { title } __typename } }
    ");

    Ok(())
}

/// The same field selected twice on one type is one field in the subgraph's response, even when
/// the subgraph's type doesn't list it, so both stay under one key and their selections merge.
/// Next to another field under that key they share one alias.
#[test]
fn provided_field_missing_from_the_subgraph_stays_one_field() -> Result<(), Box<dyn Error>> {
    init_logger();
    let supergraph = "fixture/tests/provides-missing-external-entry.supergraph.graphql";
    let query_plan = build_query_plan_with_defaults(
        supergraph,
        parse_operation(
            "query ($show: Boolean!) { media { ... on Movie { details { x } details @include(if: $show) { y } } } }",
        ),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $show: Boolean!

    fetches
      fetch               after
      [0] shelf           -

    [0] shelf
      out
        { media { ... on Movie { details { x } details @include(if: $show) { y } } __typename } }
      vars
        $show
    ");

    let query_plan = build_query_plan_with_defaults(
        supergraph,
        parse_operation(
            "query ($show: Boolean!) { media { ... on Book { details { x } } ... on Movie { details { x } details @include(if: $show) { y } } } }",
        ),
    )?;
    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $show: Boolean!

    fetches
      fetch               after
      [0] shelf           -

    [0] shelf
      out
        {
          media {
            ... on Book { details { ..._s5 } }
            ... on Movie { details { ..._s5 } details @include(if: $show) { y } }
            __typename
          }
        }
        fragment _s5 on Details { x }
      vars
        $show
    ");

    Ok(())
}
