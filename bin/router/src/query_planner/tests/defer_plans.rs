//! `@defer` operations over a set of composed supergraphs (`fixtures/defer_plans`). These
//! snapshot the display plan, to read through and spot a deferred fetch in the wrong place.

use std::error::Error;

use crate::query_planner::tests::testkit::{
    build_defer_display_plan, build_query_plan_with_defaults, init_logger,
};
use crate::query_planner::utils::parsing::parse_operation;

fn show(supergraph: &str, query: &str) -> Result<String, Box<dyn Error>> {
    init_logger();
    let path = format!("src/query_planner/tests/fixtures/defer_plans/{supergraph}.graphql");
    match build_defer_display_plan(&path, parse_operation(query)) {
        Ok(plan) => Ok(plan.to_string()),
        // `@defer(if: false)` is gone after normalization, so it's a plain plan
        Err(e) if e.to_string() == "the operation has no @defer" => {
            Ok(build_query_plan_with_defaults(&path, parse_operation(query))?.to_string())
        }
        Err(e) => Err(e),
    }
}

#[test]
fn same_subgraph_defer_under_a_value_type() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("same_subgraph_defer_under_a_value_type", r#"
            {
              t {
                v {
                  a
                  ... @defer {
                    b
                  }
                }
              }
            }

"#)?, @r"
    fetches
      fetch               after
      [0] Subgraph1       -
      [1] Subgraph2       [0]

    [0] Subgraph1
      out
        { t { __typename id } }

    [1] Subgraph2   after [0]
      merge
        t
      in
        ... on T { __typename id }
      out
        ... on T { v { a b } }
    ");
    Ok(())
}

#[test]
fn same_subgraph_defer_before_a_field() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("same_subgraph_defer_before_a_field", r#"
            {
              t {
                ... @defer {
                  v1
                }
                v2
              }
            }

"#)?, @r"
    fetches
      fetch               after
      [0] Subgraph1       -
      [1] Subgraph2       [0]

    [0] Subgraph1
      out
        { t { v1 __typename id } }

    [1] Subgraph2   after [0]
      merge
        t
      in
        ... on T { __typename id }
      out
        ... on T { v2 }
    ");
    Ok(())
}

#[test]
fn defer_resuming_in_the_same_subgraph() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("defer_resuming_in_the_same_subgraph", r#"
          {
            t {
              v0
              ... @defer {
                v1
              }
            }
          }

"#)?, @r"
    fetches
      fetch               after
      [0] Subgraph1       -
      [1] Subgraph1       [0]

    [0] Subgraph1
      out
        { t { v0 __typename id } }

    [1] Subgraph1   after [0]
      defer
        [0] at t
      merge
        t
      in
        ... on T { __typename id }
      out
        ... on T { v1 }
    ");
    Ok(())
}

#[test]
fn defer_multiple_fields_in_different_subgraphs() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("defer_multiple_fields_in_different_subgraphs", r#"
          {
            t {
              v0
              ... @defer {
                v1
                v2
                v3
              }
            }
          }

"#)?, @r"
    fetches
      fetch               after
      [0] Subgraph1       -
      [1] Subgraph1       [0]
      [2] Subgraph2       [0]
      [3] Subgraph3       [0]

    [0] Subgraph1
      out
        { t { v0 __typename id } }

    [1] Subgraph1   after [0]
      defer
        [0] at t
      merge
        t
      in
        ... on T { __typename id }
      out
        ... on T { v1 }

    [2] Subgraph2   after [0]
      defer
        [0] at t
      merge
        t
      in
        ... on T { __typename id }
      out
        ... on T { v2 }

    [3] Subgraph3   after [0]
      defer
        [0] at t
      merge
        t
      in
        ... on T { __typename id }
      out
        ... on T { v3 }
    ");
    Ok(())
}

#[test]
fn multiple_non_nested_defer_plus_label_handling() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("multiple_non_nested_defer_plus_label_handling", r#"
          {
            t {
              v0
              ... @defer(label: "defer_v1") {
                v1
              }
              ... @defer {
                v2
              }
              v3 {
                x
                ... @defer(label: "defer_in_v3") {
                  y
                }
              }
            }
          }

"#)?, @r"
    fetches
      fetch               after
      [0] Subgraph1       -
      [1] Subgraph1       [0]
      [2] Subgraph2       [0]
      [3] Subgraph2       [0]
      [4] Subgraph3       [3]
      [5] Subgraph3       [3]

    [0] Subgraph1
      out
        { t { v0 __typename id } }

    [1] Subgraph1   after [0]
      defer
        [1] at t
      merge
        t
      in
        ... on T { __typename id }
      out
        ... on T { v1 }

    [2] Subgraph2   after [0]
      defer
        [2] at t
      merge
        t
      in
        ... on T { __typename id }
      out
        ... on T { v2 }

    [3] Subgraph2   after [0]
      merge
        t
      in
        ... on T { __typename id }
      out
        ... on T { v3 { __typename id } }

    [4] Subgraph3   after [3]
      defer
        [0] at t.v3
      merge
        t.v3
      in
        ... on U { __typename id }
      out
        ... on U { y }

    [5] Subgraph3   after [3]
      merge
        t.v3
      in
        ... on U { __typename id }
      out
        ... on U { x }
    ");
    Ok(())
}

#[test]
fn defer_on_value_types() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("defer_on_value_types", r#"
          {
            me {
              ... @defer {
                messages {
                  ... @defer {
                    body {
                      lines
                    }
                  }
                }
              }
            }
          }

"#)?, @r"
    fetches
      fetch               after
      [0] Subgraph1       -
      [1] Subgraph2       [0]

    [0] Subgraph1
      out
        { me { __typename id } }

    [1] Subgraph2   after [0]
      defer
        [0] at me
      merge
        me
      in
        ... on User { __typename id }
      out
        ... on User { messages { body { lines } } }
    ");
    Ok(())
}

#[test]
fn direct_nesting_on_entity() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("direct_nesting_on_entity", r#"
          {
            me {
              name
              ... @defer {
                age
                ... @defer {
                  address
                }
              }
            }
          }

"#)?, @r"
    fetches
      fetch               after
      [0] Subgraph1       -
      [1] Subgraph2       [0]
      [2] Subgraph2       [0]

    [0] Subgraph1
      out
        { me { name __typename id } }

    [1] Subgraph2   after [0]
      defer
        [0] at me
      merge
        me
      in
        ... on User { __typename id }
      out
        ... on User { age }

    [2] Subgraph2   after [0]
      defer
        [1] at me
      merge
        me
      in
        ... on User { __typename id }
      out
        ... on User { address }
    ");
    Ok(())
}

#[test]
fn defer_on_entity_with_an_unused_key() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("defer_on_entity_with_an_unused_key", r#"
            {
              t {
                ... @defer {
                  a
                  ... @defer {
                    b
                  }
                }
              }
            }

"#)?, @r"
    fetches
      fetch               after
      [0] Subgraph1       -

    [0] Subgraph1
      out
        { t { a b } }
    ");
    Ok(())
}

#[test]
fn defer_on_mutation_in_same_subgraph() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("defer_on_mutation_in_same_subgraph", r#"
            mutation mut {
              update1 {
                v0
                ... @defer {
                  v1
                }
              }
              update2 {
                v1
                ... @defer {
                  v0
                  v2
                }
              }
            }

"#)?, @r"
    fetches
      fetch               after
      [0] Subgraph1       -
      [1] Subgraph1       [0]
      [2] Subgraph1       [0]
      [3] Subgraph2       [0]

    [0] Subgraph1
      out
        { update1 { v0 __typename id } update2 { v1 __typename id } }
      mutation

    [1] Subgraph1   after [0]
      defer
        [0] at update1
      merge
        update1
      in
        ... on T { __typename id }
      out
        ... on T { v1 }

    [2] Subgraph1   after [0]
      defer
        [1] at update2
      merge
        update2
      in
        ... on T { __typename id }
      out
        ... on T { v0 }

    [3] Subgraph2   after [0]
      defer
        [1] at update2
      merge
        update2
      in
        ... on T { __typename id }
      out
        ... on T { v2 }
    ");
    Ok(())
}

#[test]
fn defer_on_mutation_on_different_subgraphs() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("defer_on_mutation_on_different_subgraphs", r#"
            mutation mut {
              update1 {
                v0
                ... @defer {
                  v1
                }
              }
              update2 {
                v1
                ... @defer {
                  v0
                  v2
                }
              }
            }

"#)?, @r"
    fetches
      fetch               after
      [0] Subgraph1       -
      [1] Subgraph1       [0]
      [2] Subgraph2       -
      [3] Subgraph1       [2]
      [4] Subgraph2       [2]
      [5] Subgraph1       [2]

    [0] Subgraph1
      out
        { update1 { v0 __typename id } }
      mutation

    [1] Subgraph1   after [0]
      defer
        [0] at update1
      merge
        update1
      in
        ... on T { __typename id }
      out
        ... on T { v1 }

    [2] Subgraph2
      out
        { update2 { __typename id } }
      mutation

    [3] Subgraph1   after [2]
      defer
        [1] at update2
      merge
        update2
      in
        ... on T { __typename id }
      out
        ... on T { v0 }

    [4] Subgraph2   after [2]
      defer
        [1] at update2
      merge
        update2
      in
        ... on T { __typename id }
      out
        ... on T { v2 }

    [5] Subgraph1   after [2]
      merge
        update2
      in
        ... on T { __typename id }
      out
        ... on T { v1 }
    ");
    Ok(())
}

#[test]
fn defer_on_multi_dependency_deferred_section() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("defer_on_multi_dependency_deferred_section", r#"
          {
            t {
              v1
              v2
              v3
              ... @defer {
                v4
              }
            }
          }

"#)?, @r"
    fetches
      fetch               after
      [0] Subgraph1       -
      [1] Subgraph2       [0]
      [2] Subgraph3       [0]
      [3] Subgraph2       [0]
      [4] Subgraph3       [0]
      [5] Subgraph4       [0], [1], [2]

    [0] Subgraph1
      out
        { t { v1 __typename id0 } }

    [1] Subgraph2   after [0]
      defer
        [0] at t
      merge
        t
      in
        ... on T { __typename id0 }
      out
        ... on T { id1 }

    [2] Subgraph3   after [0]
      defer
        [0] at t
      merge
        t
      in
        ... on T { __typename id0 }
      out
        ... on T { id2 }

    [3] Subgraph2   after [0]
      merge
        t
      in
        ... on T { __typename id0 }
      out
        ... on T { v2 }

    [4] Subgraph3   after [0]
      merge
        t
      in
        ... on T { __typename id0 }
      out
        ... on T { v3 }

    [5] Subgraph4   after [0], [1], [2]
      defer
        [0] at t
      merge
        t
      in
        ... on T { __typename id1 id2 }
      out
        ... on T { v4 }
    ");
    Ok(())
}

#[test]
fn requirements_of_deferred_fields_are_deferred() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("requirements_of_deferred_fields_are_deferred", r#"
            {
              t {
                v1
                ... @defer {
                  v2
                }
              }
            }

"#)?, @r"
    fetches
      fetch               after
      [0] Subgraph1       -
      [1] Subgraph3       [0]
      [2] Subgraph2       [0], [1]

    [0] Subgraph1
      out
        { t { v1 __typename id } }

    [1] Subgraph3   after [0]
      defer
        [0] at t
      merge
        t
      in
        ... on T { __typename id }
      out
        ... on T { v3 }

    [2] Subgraph2   after [0], [1]
      defer
        [0] at t
      merge
        t
      in
        ... on T { __typename id v3 }
      out
        ... on T { v2 }
    ");
    Ok(())
}

#[test]
fn provides_are_ignored_for_deferred_fields() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("provides_are_ignored_for_deferred_fields", r#"
            {
              t {
                v1
                ... @defer {
                  v2
                }
              }
            }

"#)?, @r"
    fetches
      fetch               after
      [0] Subgraph1       -

    [0] Subgraph1
      out
        { t { v1 v2 } }
    ");
    Ok(())
}

#[test]
fn defer_with_multiple_conditions_and_labels() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("defer_with_multiple_conditions_and_labels", r#"
            query ($cond1: Boolean, $cond2: Boolean) {
              t {
                x
                ... @defer(if: $cond1, label: "foo") {
                  y
                }
                ... @defer(if: $cond2, label: "bar") {
                  u {
                    a
                    ... @defer(if: $cond1) {
                      b
                    }
                  }
                }
              }
            }

"#)?, @r"
    fetches
      fetch               after
      [0] Subgraph1       -
      [1] Subgraph3       [0]
      [2] Subgraph2       [0]
      [3] Subgraph1       [0]
      [4] Subgraph2       [0]
      [5] Subgraph3       [0]
      [6] Subgraph3       [3]

    [0] Subgraph1
      out
        {
          t {
            x
            ... on T @include(if: $__none_0) { ... on T { __typename id } }
            ... on T @include(if: $__none_2) {
              ... on T {
                u { a ... on U @include(if: $__none_0) { ... on U { __typename id } } __typename id }
              }
            }
            __typename
            id
          }
        }

    [1] Subgraph3   after [0]
      defer
        [0] at t.u
      merge
        t.u
      in
        ... on U { __typename id }
      out
        ... on U {
          ... on U @include(if: $__none_2) { ... on U { ... on U @include(if: $__none_1) { ..._u32 } } }
          ... on U @include(if: $__none_3) { ... on U @include(if: $__none_1) { ..._u32 } }
        }
        fragment _u32 on U { b }

    [2] Subgraph2   after [0]
      defer
        [1] at t
      merge
        t
      in
        ... on T { __typename id }
      out
        ... on T { ... on T @include(if: $__none_1) { y } }

    [3] Subgraph1   after [0]
      defer
        [2] at t
      merge
        t
      in
        ... on T { __typename id }
      out
        ... on T {
          ... on T @include(if: $__none_3) {
            u { a ... on U @include(if: $__none_0) { ... on U { __typename id } } __typename id }
          }
        }

    [4] Subgraph2   after [0]
      merge
        t
      in
        ... on T { __typename id }
      out
        ... on T { ... on T @include(if: $__none_0) { ... on T { y } } }

    [5] Subgraph3   after [0]
      merge
        t.u
      in
        ... on U { __typename id }
      out
        ... on U {
          ... on U @include(if: $__none_2) {
            ... on U { ... on U @include(if: $__none_0) { ... on U { b } } }
          }
        }

    [6] Subgraph3   after [3]
      defer
        [2] at t
      merge
        t.u
      in
        ... on U { __typename id }
      out
        ... on U {
          ... on U @include(if: $__none_3) { ... on U @include(if: $__none_0) { ... on U { b } } }
        }
    ");
    Ok(())
}

#[test]
fn interface_has_different_definitions_between_subgraphs() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("interface_has_different_definitions_between_subgraphs", r#"
          query Dimensions {
            i {
              a
              b
              ... @defer {
                c
              }
            }
          }

"#)?, @r"
    fetches
      fetch               after
      [0] Subgraph1       -
      [1] Subgraph2       [0]

    [0] Subgraph1
      out
        { i { a c __typename ... on T { __typename id a } } }

    [1] Subgraph2   after [0]
      merge
        i
      in
        ... on T { __typename id a }
      out
        ... on T { b }
    ");
    Ok(())
}

#[test]
fn fragments_expand_into_same_field_regardless_of_defer() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("fragments_expand_into_same_field_regardless_of_defer", r#"
            {
              t {
                ...Fragment1
                ...Fragment2 @defer
              }
            }

            fragment Fragment1 on T {
              x
              y
            }

            fragment Fragment2 on T {
              y
              z
            }

"#)?, @r"
    fetches
      fetch               after
      [0] Subgraph1       -
      [1] Subgraph2       [0]
      [2] Subgraph2       [0]

    [0] Subgraph1
      out
        { t { __typename id } }

    [1] Subgraph2   after [0]
      defer
        [0] at t
      merge
        t
      in
        ... on T { __typename id }
      out
        ... on T { z }

    [2] Subgraph2   after [0]
      merge
        t
      in
        ... on T { __typename id }
      out
        ... on T { x y }
    ");
    Ok(())
}

#[test]
fn do_not_merge_query_branches_with_defer() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("do_not_merge_query_branches_with_defer", r#"
          {
            t {
              a
              ... @defer {
                b
              }
              ... @defer {
                c
              }
            }
          }

"#)?, @r"
    fetches
      fetch               after
      [0] Subgraph1       -
      [1] Subgraph1       [0]
      [2] Subgraph2       [0]

    [0] Subgraph1
      out
        { t { a __typename id } }

    [1] Subgraph1   after [0]
      defer
        [0] at t
      merge
        t
      in
        ... on T { __typename id }
      out
        ... on T { b }

    [2] Subgraph2   after [0]
      defer
        [1] at t
      merge
        t
      in
        ... on T { __typename id }
      out
        ... on T { c }
    ");
    Ok(())
}

#[test]
fn defer_only_the_key_of_an_entity() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("defer_only_the_key_of_an_entity", r#"
          {
            t {
              v0
              ... @defer {
                id
              }
            }
          }

"#)?, @r"
    fetches
      fetch               after
      [0] Subgraph1       -

    [0] Subgraph1
      out
        { t { v0 id } }
    ");
    Ok(())
}

#[test]
fn the_path_in_defer_includes_traversed_fragments() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("the_path_in_defer_includes_traversed_fragments", r#"
          {
            i {
              ... on A {
                t {
                  v1
                  ... @defer {
                    v2
                  }
                }
              }
            }
          }

"#)?, @r"
    fetches
      fetch               after
      [0] Subgraph1       -
      [1] Subgraph1       [0]

    [0] Subgraph1
      out
        { i { ... on A { t { v1 __typename id } } __typename } }

    [1] Subgraph1   after [0]
      defer
        [0] at i|[A].t
      merge
        i.t
      in
        ... on T { __typename id }
      out
        ... on T { v2 }
    ");
    Ok(())
}

#[test]
fn sibling_defers_on_an_interface_from_the_same_subgraph() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("catalog_reviews_people", r#"
          {
            node(id: "b1") {
              ... @defer { title }
              ... @defer { title }
            }
          }
"#)?, @r#"
    fetches
      fetch               after
      [0] catalog         -

    [0] catalog
      out
        { node(id: "b1") { title __typename } }
    "#);
    Ok(())
}

#[test]
fn defer_on_an_interface_from_the_same_subgraph() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("catalog_reviews_people", r#"
          {
            node(id: "b1") {
              ... @defer { title }
            }
          }
"#)?, @r#"
    fetches
      fetch               after
      [0] catalog         -

    [0] catalog
      out
        { node(id: "b1") { title __typename } }
    "#);
    Ok(())
}

#[test]
fn sibling_defers_both_reading_from_a_subgraph_with_a_conditional_field(
) -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("catalog_reviews_people", r#"
          query ($v: Boolean!) {
            shelf {
              items {
                ... on Book @defer { reviews { by @include(if: $v) { name } } }
                ... on Book @defer { rating }
              }
            }
          }
"#)?, @r"
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] catalog         -
      [1] reviews         [0]
      [2] reviews         [0]
      [3] catalog         [1]

    [0] catalog
      out
        { shelf { items { ... on Book { __typename id } ... on Book { __typename id } __typename } } }

    [1] reviews   after [0]
      defer
        [0] at shelf.items.@
      merge
        shelf.items.@
      in
        ... on Book { __typename id }
      out
        ... on Book { reviews { by @include(if: $v) { __typename id } } }
      vars
        $v

    [2] reviews   after [0]
      defer
        [1] at shelf.items.@
      merge
        shelf.items.@
      in
        ... on Book { __typename id }
      out
        ... on Book { rating }

    [3] catalog   after [1]
      defer
        [0] at shelf.items.@
      merge
        shelf.items.@.reviews.@.by
      in
        ... on Person { __typename id }
      out
        ... on Person { name }
    ");
    Ok(())
}

#[test]
fn sibling_defers_with_the_same_field_one_under_a_skip() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("catalog_reviews_people", r#"
          query ($v: Boolean!) {
            nodes {
              ... on Book @defer { summary reviews { by { email } } }
              ... on Book @defer { summary reviews { by { email @skip(if: $v) } } }
            }
          }
"#)?, @r"
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] catalog         -
      [1] reviews         [0]
      [2] reviews         [0]
      [3] people          [1]
      [4] people          [1]

    [0] catalog
      out
        { nodes { ... on Book { __typename id title } ... on Book { __typename id title } __typename } }

    [1] reviews   after [0]
      defer
        [0] at nodes.@
      merge
        nodes.@
      in
        ... on Book { __typename id title }
      out
        ... on Book { reviews { by { ..._s16 } by { ..._s16 } } summary }
        fragment _s16 on Person { __typename id }

    [2] reviews   after [0]
      defer
        [1] at nodes.@
      merge
        nodes.@
      in
        ... on Book { __typename id title }
      out
        ... on Book { summary }

    [3] people   after [1]
      defer
        [0] at nodes.@
      merge
        nodes.@.reviews.@.by
      in
        ... on Person { __typename id }
      out
        ... on Person { email }

    [4] people   after [1]
      defer
        [1] at nodes.@
      merge
        nodes.@.reviews.@.by
      in
        ... on Person { __typename id }
      out
        ... on Person { email @skip(if: $v) }
      vars
        $v
    ");
    Ok(())
}

#[test]
fn entity_call_of_the_primary_part_and_a_deferred_root_field() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("catalog_reviews_people", r#"
          {
            nodes { ... on Movie { rating } id }
            ... @defer { nodes { ... on Movie { rating } } }
          }
"#)?, @r"
    fetches
      fetch               after
      [0] catalog         -
      [1] reviews         [0]

    [0] catalog
      out
        { nodes { ... on Movie { __typename id } id __typename ... on Movie { __typename id } } }

    [1] reviews   after [0]
      merge
        nodes.@
      in
        ... on Movie { __typename id }
      out
        ... on Movie { rating }
    ");
    Ok(())
}

#[test]
fn key_field_also_asked_for_under_a_skip() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(show("catalog_reviews_people", r#"
          query ($v: Boolean!) {
            book(id: "b2") {
              ... @defer { id @skip(if: $v) summary __typename }
            }
          }
"#)?, @r#"
    variables
      $v: Boolean!

    fetches
      fetch               after
      [0] catalog         -
      [1] reviews         [0]

    [0] catalog
      out
        { book(id: "b2") { id @skip(if: $v) __typename id title } }
      vars
        $v

    [1] reviews   after [0]
      defer
        [0] at book
      merge
        book
      in
        ... on Book { __typename id title }
      out
        ... on Book { summary }
    "#);
    Ok(())
}
