use super::testkit::{build_query_plan_from_sdl, build_query_plan_with_defaults, read_supergraph};
use crate::query_planner::utils::parsing::parse_operation;
use std::error::Error;

#[test]
fn mutation_results_supply_context_in_root_field_order() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(
            r#"mutation { first: updateUser(id: "1") { txs { amount } } second: updateUser(id: "2") { txs { amount } } }"#,
        ),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r#"
    fetches
      fetch               after
      [0] a               -
      [1] a               [0]
      [2] a               -
      [3] a               [2]

    [0] a
      out
        { first: updateUser(id: "1") { txs { __typename id } __typename currency } }
      mutation

    [1] a   after [0]
      merge
        first.txs.@
      in
        ... on Transaction { __typename id }
      out
        ... on Transaction { amount(code: $__context_0) }
      context
        $__context_0 = first { currency }

    [2] a
      out
        { second: updateUser(id: "2") { txs { __typename id } __typename currency } }
      mutation

    [3] a   after [2]
      merge
        second.txs.@
      in
        ... on Transaction { __typename id }
      out
        ... on Transaction { amount(code: $__context_1) }
      context
        $__context_1 = second { currency }
    "#);
    Ok(())
}

#[test]
fn multi_type_fetch_preserves_contexts_from_different_ancestors() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-outer.supergraph.graphql",
        parse_operation("{ outer { user { entries { ... on Transaction { amount } ... on Adjustment { amount } } } } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r"
    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        {
          outer {
            user {
              entries {
                ... on Transaction { __typename id }
                ... on Adjustment { __typename id }
                __typename
              }
              __typename
              currency
            }
            __typename
            code
          }
        }

    [1] a   after [0]
      merge
        outer.user.entries.@
      in
        ... on Transaction { __typename id } ... on Adjustment { __typename id }
      out
        ... on Transaction { amount(code: $__context_0) }
        ... on Adjustment { amount(code: $__context_1) }
      context
        $__context_0 = outer.user { currency }
        $__context_1 = outer { code }
    ");
    insta::assert_snapshot!(format!("{plan}"), @r"
    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        {
          outer {
            user {
              entries {
                ... on Transaction { __typename id }
                ... on Adjustment { __typename id }
                __typename
              }
              __typename
              currency
            }
            __typename
            code
          }
        }

    [1] a   after [0]
      merge
        outer.user.entries.@
      in
        ... on Transaction { __typename id } ... on Adjustment { __typename id }
      out
        ... on Transaction { amount(code: $__context_0) }
        ... on Adjustment { amount(code: $__context_1) }
      context
        $__context_0 = outer.user { currency }
        $__context_1 = outer { code }
    ");
    Ok(())
}

#[test]
fn context_variables_do_not_collide_with_client_variables_or_requires() -> Result<(), Box<dyn Error>>
{
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation("query($__context_0: Int = 2, $__context_1: Boolean!, $__context_3: Int) { users { txs { required(multiplier: $__context_0) @include(if: $__context_1) amount(multiplier: $__context_3) } } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r"
    variables
      $__context_0: Int = 2, $__context_1: Boolean!, $__context_3: Int

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] a               [0], [1]

    [0] a
      out
        {
          users {
            txs { __typename ... on Transaction @include(if: $__context_1) { __typename id } id }
            __typename
            currency
          }
        }
      vars
        $__context_1

    [1] b   after [0]
      merge
        users.@.txs.@
      in
        ... on Transaction { __typename id }
      out
        ... on Transaction { ... on Transaction @include(if: $__context_1) { base } }
      vars
        $__context_1

    [2] a   after [0], [1]
      alias _e0
        merge
          users.@.txs.@
        in
          ... on Transaction { __typename id }
        out
          ... on Transaction { amount(multiplier: $__context_3, code: $__context_4) }
        context
          $__context_4 = users.@ { currency }
      alias _e1
        merge
          users.@.txs.@
        in
          ... on Transaction { __typename id base }
        out
          ... on Transaction {
            required(multiplier: $__context_0, code: $__context_2) @include(if: $__context_1)
          }
        context
          $__context_2 = users.@ { currency }
      vars
        $__context_0, $__context_1, $__context_3
    ");
    Ok(())
}

#[test]
fn batch_context_variables_do_not_collide_with_client_variables() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation("query($__context_0: Int!, $__batch_reps_0: Int!) { users { txs { amount(multiplier: $__context_0) } } secondUsers { txs { amount(multiplier: $__batch_reps_0) } } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r"
    variables
      $__context_0: Int!, $__batch_reps_0: Int!

    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        { users { ..._s2 } secondUsers { ..._s2 } }
        fragment _s2 on User { txs { __typename id } __typename currency }

    [1] a   after [0]
      alias _e0
        merge
          secondUsers.@.txs.@
        in
          ... on Transaction { __typename id }
        out
          ... on Transaction { amount(multiplier: $__batch_reps_0, code: $__context_2) }
        context
          $__context_2 = secondUsers.@ { currency }
      alias _e1
        merge
          users.@.txs.@
        in
          ... on Transaction { __typename id }
        out
          ... on Transaction { amount(multiplier: $__context_0, code: $__context_1) }
        context
          $__context_1 = users.@ { currency }
      vars
        $__context_0, $__batch_reps_0
    ");
    Ok(())
}

#[test]
fn context_under_conditional_ancestor_fragments() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation("query($skip: Boolean!, $include: Boolean!) { viewer { ... on User @include(if: $include) { txs { fromUnion @skip(if: $skip) } } ... on Other @skip(if: $skip) { txs { fromUnion @include(if: $include) } } } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r"
    variables
      $skip: Boolean!, $include: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        {
          viewer {
            ... on User @include(if: $include) {
              txs { __typename ... on Transaction @skip(if: $skip) { __typename id } }
            }
            ... on Other @skip(if: $skip) {
              txs { __typename ... on Transaction @include(if: $include) { __typename id } }
            }
            __typename
            ... on User { currency }
            ... on Other { currency }
          }
        }
      vars
        $skip, $include

    [1] a   after [0]
      merge
        viewer.txs.@
      in
        ... on Transaction { __typename id }
      out
        ... on Transaction {
          ... on Transaction @include(if: $include) { fromUnion(code: $__context_0) @skip(if: $skip) }
          ... on Transaction @skip(if: $skip) { fromUnion(code: $__context_0) @include(if: $include) }
        }
      context
        $__context_0 = viewer { __typename ...on User{currency} ...on Other{currency} }
      vars
        $skip, $include
    ");
    Ok(())
}

#[test]
fn single_subgraph_nearest_ancestor() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(r#"{ users { txs { amount } } }"#),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        { users { txs { __typename id } __typename currency } }

    [1] a   after [0]
      merge
        users.@.txs.@
      in
        ... on Transaction { __typename id }
      out
        ... on Transaction { amount(code: $__context_0) }
      context
        $__context_0 = users.@ { currency }
    ");

    Ok(())
}

#[test]
fn nested_ancestor_picks_nearest() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(r#"{ users { child { txs { amount } } } }"#),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        { users { child { txs { __typename id } __typename currency } } }

    [1] a   after [0]
      merge
        users.@.child.txs.@
      in
        ... on Transaction { __typename id }
      out
        ... on Transaction { amount(code: $__context_0) }
      context
        $__context_0 = users.@.child { currency }
    ");

    Ok(())
}

#[test]
fn ancestor_through_non_context_wrapper() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(r#"{ users { wrapper { txs { amount } } } }"#),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        { users { wrapper { txs { __typename id } } __typename currency } }

    [1] a   after [0]
      merge
        users.@.wrapper.txs.@
      in
        ... on Transaction { __typename id }
      out
        ... on Transaction { amount(code: $__context_0) }
      context
        $__context_0 = users.@ { currency }
    ");

    Ok(())
}

#[test]
fn interface_context() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(r#"{ account { txs { fromInterface } } }"#),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        { account { txs { __typename id } __typename currency } }

    [1] a   after [0]
      merge
        account.txs.@
      in
        ... on Transaction { __typename id }
      out
        ... on Transaction { fromInterface(code: $__context_0) }
      context
        $__context_0 = account { currency }
    ");

    Ok(())
}

/// The client selects `prop` too, so the one fetch from `b` serves both the client and the
/// context.
#[test]
fn context_producer_dropped_for_the_clients_fetch_is_replaced() -> Result<(), Box<dyn Error>> {
    let fixture = "fixture/tests/context-remote-producer.supergraph.graphql";
    let with_prop =
        build_query_plan_with_defaults(fixture, parse_operation("{ t { prop u { id field } } }"))?;
    insta::assert_snapshot!(format!("{}", with_prop), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] a               [0], [1]

    [0] a
      out
        { t { u { id __typename } __typename id } }

    [1] b   after [0]
      merge
        t
      in
        ... on T { __typename id }
      out
        ... on T { prop }

    [2] a   after [0], [1]
      merge
        t.u
      in
        ... on U { __typename id }
      out
        ... on U { field(a: $__context_0) }
      context
        $__context_0 = t { prop }
    ");

    Ok(())
}

#[test]
fn remote_context_producer_precedes_consumer() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-remote-producer.supergraph.graphql",
        parse_operation("{ t { u { id field } } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] a               [0], [1]

    [0] a
      out
        { t { u { id __typename } __typename id } }

    [1] b   after [0]
      merge
        t
      in
        ... on T { __typename id }
      out
        ... on T { prop }

    [2] a   after [0], [1]
      merge
        t.u
      in
        ... on U { __typename id }
      out
        ... on U { field(a: $__context_0) }
      context
        $__context_0 = t { prop }
    ");
    Ok(())
}

#[test]
fn context_selection_crosses_subgraphs_multiple_times() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-multi-hop.supergraph.graphql",
        parse_operation("{ t { u { field } } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] a               [1]
      [3] a               [0], [1], [2]

    [0] a
      out
        { t { u { __typename id } __typename a { __typename id } } }

    [1] b   after [0]
      merge
        t.a
      in
        ... on A { __typename id }
      out
        ... on A { b { __typename id } }

    [2] a   after [1]
      merge
        t.a.b
      in
        ... on B { __typename id }
      out
        ... on B { c { prop } }

    [3] a   after [0], [1], [2]
      merge
        t.u
      in
        ... on U { __typename id }
      out
        ... on U { field(a: $__context_0) }
      context
        $__context_0 = t { a{b{c{prop}}} }
    ");
    Ok(())
}

#[test]
fn query_root_context_selects_a_sibling_field() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-query-root.supergraph.graphql",
        parse_operation("{ product { price } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r"
    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        { product { __typename id } me { locale } }

    [1] a   after [0]
      merge
        product
      in
        ... on Product { __typename id }
      out
        ... on Product { price(locale: $__context_0) }
      context
        $__context_0 = (root) { me{locale} }
    ");
    Ok(())
}

#[test]
fn context_is_resolved_before_a_key_transition() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-before-key-transition.supergraph.graphql",
        parse_operation("{ customer { child { id prop } } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { customer { child { id __typename } __typename identifiers { legacyUserId } } }

    [1] b   after [0]
      merge
        customer.child
      in
        ... on Child { __typename id }
      out
        ... on Child { prop(legacyUserId: $__context_0) }
      context
        $__context_0 = customer { identifiers{legacyUserId} }
    ");
    Ok(())
}

#[test]
fn context_value_reuses_an_existing_fetch() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-existing-fetch.supergraph.graphql",
        parse_operation("{ t { u { id field } } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { t { u { id __typename } __typename prop } }

    [1] b   after [0]
      merge
        t.u
      in
        ... on U { __typename id }
      out
        ... on U { field(a: $__context_0) }
      context
        $__context_0 = t { prop }
    ");
    Ok(())
}

#[test]
fn list_context_argument_preserves_its_type() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-list-argument.supergraph.graphql",
        parse_operation("{ t { u { field } } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r"
    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        { t { u { __typename id } __typename prop } }

    [1] a   after [0]
      merge
        t.u
      in
        ... on U { __typename id }
      out
        ... on U { field(a: $__context_0) }
      context
        $__context_0 = t { prop }
    ");
    Ok(())
}

#[test]
fn multiple_context_arguments_merge_into_an_ancestor_fetch() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-merged-arguments.supergraph.graphql",
        parse_operation("{ customer { accounts { foo { id } } } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r"
    fetches
      fetch               after
      [0] b               -
      [1] c               [0]

    [0] b
      out
        { customer { __typename identifiers { id5 } mid id } }

    [1] c   after [0]
      merge
        customer
      in
        ... on Customer { __typename id }
      out
        ... on Customer {
          accounts { __typename id }
          accounts { foo(ctx_id5: $__context_0, ctx_mid: $__context_1) { id } }
        }
      context
        $__context_0 = customer { identifiers{id5} }
        $__context_1 = customer { mid }
    ");
    Ok(())
}

#[test]
fn unrelated_objects_share_a_context_name() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-shared-duck.supergraph.graphql",
        parse_operation("{ foo { u { field } } bar { u { field } } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r"
    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        { foo { u { ..._s4 } __typename prop } bar { u { ..._s4 } __typename prop } }
        fragment _s4 on U { __typename id }

    [1] a   after [0]
      alias _e0
        merge
          bar.u
        in
          ... on U { __typename id }
        out
          ... on U { field(a: $__context_1) }
        context
          $__context_1 = bar { prop }
      alias _e1
        merge
          foo.u
        in
          ... on U { __typename id }
        out
          ... on U { field(a: $__context_0) }
        context
          $__context_0 = foo { prop }
    ");
    Ok(())
}

#[test]
fn shared_context_name_selects_fields_by_type() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-shared-conditions.supergraph.graphql",
        parse_operation("{ foo { u { field } } bar { u { field } } }"),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r"
    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        { foo { u { ..._s4 } __typename prop } bar { u { ..._s4 } __typename prop2 } }
        fragment _s4 on U { __typename id }

    [1] a   after [0]
      alias _e0
        merge
          bar.u
        in
          ... on U { __typename id }
        out
          ... on U { field(a: $__context_1) }
        context
          $__context_1 = bar { __typename ...on Foo{prop} ...on Bar{prop2} }
      alias _e1
        merge
          foo.u
        in
          ... on U { __typename id }
        out
          ... on U { field(a: $__context_0) }
        context
          $__context_0 = foo { __typename ...on Foo{prop} ...on Bar{prop2} }
    ");
    Ok(())
}

#[test]
fn union_context_with_type_conditions() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(
            r#"{ viewer { ... on User { txs { fromUnion } } ... on Other { txs { fromUnion } } } }"#,
        ),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        {
          viewer {
            ... on User { txs { ..._s5 } }
            ... on Other { txs { ..._s5 } }
            __typename
            ... on User { currency }
            ... on Other { currency }
          }
        }
        fragment _s5 on Transaction { __typename id }

    [1] a   after [0]
      merge
        viewer|[User].txs.@
      in
        ... on Transaction { __typename id }
      out
        ... on Transaction { fromUnion(code: $__context_0) }
      context
        $__context_0 = viewer { __typename ...on User{currency} ...on Other{currency} }
    ");

    Ok(())
}

#[test]
fn multiple_arguments_from_different_ancestors() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-outer.supergraph.graphql",
        parse_operation(r#"{ outer { user { txs { multiple } } } }"#),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        { outer { user { txs { __typename id } __typename currency } __typename code } }

    [1] a   after [0]
      merge
        outer.user.txs.@
      in
        ... on Transaction { __typename id }
      out
        ... on Transaction { multiple(code: $__context_0, outer: $__context_1) }
      context
        $__context_0 = outer.user { currency }
        $__context_1 = outer { code }
    ");

    Ok(())
}

#[test]
fn requires_and_context_on_one_field() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(r#"{ users { txs { required } } }"#),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] a               [0], [1]

    [0] a
      out
        { users { txs { __typename id } __typename currency } }

    [1] b   after [0]
      merge
        users.@.txs.@
      in
        ... on Transaction { __typename id }
      out
        ... on Transaction { base }

    [2] a   after [0], [1]
      merge
        users.@.txs.@
      in
        ... on Transaction { __typename id base }
      out
        ... on Transaction { required(code: $__context_0) }
      context
        $__context_0 = users.@ { currency }
    ");

    Ok(())
}

#[test]
fn context_field_under_include() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(
            r#"query($include: Boolean!) { users { txs { amount @include(if: $include) } } }"#,
        ),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $include: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        {
          users {
            txs { __typename ... on Transaction @include(if: $include) { __typename id } }
            __typename
            currency
          }
        }
      vars
        $include

    [1] a   after [0]
      merge
        users.@.txs.@
      in
        ... on Transaction { __typename id }
      out
        ... on Transaction { amount(code: $__context_0) @include(if: $include) }
      context
        $__context_0 = users.@ { currency }
      vars
        $include
    ");

    Ok(())
}

#[test]
fn client_alias_colliding_with_context_key() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(r#"{ users { currency: id txs { amount } } }"#),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        { users { currency: id txs { __typename id } __typename currency_811c9dc5: currency } }

    [1] a   after [0]
      merge
        users.@.txs.@
      in
        ... on Transaction { __typename id }
      out
        ... on Transaction { amount(code: $__context_0) }
      context
        $__context_0 = users.@ { currency_811c9dc5:currency }
    ");

    Ok(())
}

#[test]
fn two_root_fields_batch_into_one_fetch() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(r#"{ users { txs { amount } } secondUsers { txs { amount } } }"#),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        { users { ..._s2 } secondUsers { ..._s2 } }
        fragment _s2 on User { txs { __typename id } __typename currency }

    [1] a   after [0]
      alias _e0
        merge
          secondUsers.@.txs.@
        in
          ... on Transaction { __typename id }
        out
          ... on Transaction { amount(code: $__context_1) }
        context
          $__context_1 = secondUsers.@ { currency }
      alias _e1
        merge
          users.@.txs.@
        in
          ... on Transaction { __typename id }
        out
          ... on Transaction { amount(code: $__context_0) }
        context
          $__context_0 = users.@ { currency }
    ");

    Ok(())
}

#[test]
fn multi_type_fetch_does_not_require_contexts_from_mutually_exclusive_ancestors(
) -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-non-null.supergraph.graphql",
        parse_operation(
            "{ viewer { ... on User { txs { amount } } ... on Other { txs { amount } } } }",
        ),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r"
    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        {
          viewer {
            ... on User { txs { __typename id } }
            ... on Other { txs { __typename id } }
            __typename
            ... on User { __typename }
            ... on Other { __typename }
          }
        }

    [1] a   after [0]
      merge
        viewer.txs.@
      in
        ... on Transaction { __typename id } ... on Adjustment { __typename id }
      out
        ... on Transaction { amount(kind: $__context_0) }
        ... on Adjustment { amount(kind: $__context_1) }
      context
        $__context_0 = viewer { __typename }
        $__context_1 = viewer { __typename }
    ");
    Ok(())
}

#[test]
fn context_field_under_skip() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(r#"query($skip: Boolean!) { users { txs { amount @skip(if: $skip) } } }"#),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    variables
      $skip: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        {
          users {
            txs { __typename ... on Transaction @skip(if: $skip) { __typename id } }
            __typename
            currency
          }
        }
      vars
        $skip

    [1] a   after [0]
      merge
        users.@.txs.@
      in
        ... on Transaction { __typename id }
      out
        ... on Transaction { amount(code: $__context_0) @skip(if: $skip) }
      context
        $__context_0 = users.@ { currency }
      vars
        $skip
    ");

    Ok(())
}

#[test]
fn client_alias_on_ancestor_field() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation(r#"{ renamed: users { txs { amount } } }"#),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        { renamed: users { txs { __typename id } __typename currency } }

    [1] a   after [0]
      merge
        renamed.@.txs.@
      in
        ... on Transaction { __typename id }
      out
        ... on Transaction { amount(code: $__context_0) }
      context
        $__context_0 = renamed.@ { currency }
    ");

    Ok(())
}

#[test]
fn cross_subgraph_merges_into_two_fetches() -> Result<(), Box<dyn Error>> {
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-cross.supergraph.graphql",
        parse_operation(r#"{ user { lastTransaction { amountInUserCurrency } } }"#),
    )?;

    insta::assert_snapshot!(format!("{}", query_plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { user { __typename userCurrency { isoCode } id } }

    [1] b   after [0]
      merge
        user
      in
        ... on User { __typename id }
      out
        ... on User {
          lastTransaction { __typename id }
          lastTransaction { amountInUserCurrency(currencyCode: $__context_0) }
        }
      context
        $__context_0 = user { userCurrency{isoCode} }
    ");

    Ok(())
}

#[test]
fn context_in_requires_selection_is_fetched_with_its_context() {
    // inline, not a fixture, so `generated` doesn't plan random operations against it
    let supergraph = r#"
        enum join__Graph {
            A @join__graph(name: "a", url: "")
            B @join__graph(name: "b", url: "")
        }
        type Query @join__type(graph: A) @join__type(graph: B) {
            outer: Outer @join__field(graph: A)
        }
        type Outer @join__type(graph: A) @context(name: "a__outer") {
            code: String
            user: User
        }
        type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
            id: ID!
            txs: [Transaction] @join__field(graph: A) @join__field(graph: B, external: true)
            total: Int @join__field(graph: B, requires: "txs { amount }")
        }
        type Transaction @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
            id: ID!
            amount: Int @join__field(graph: A, contextArguments: [
                {context: "a__outer", name: "code", type: "String", selection: "{ code }"}
            ]) @join__field(graph: B, external: true)
        }
    "#;
    let plan = build_query_plan_from_sdl(
        supergraph,
        parse_operation("{ outer { user { total } } }"),
        Default::default(),
        Default::default(),
    )
    .unwrap();

    insta::assert_snapshot!(plan.to_string(), @r"
    fetches
      fetch               after
      [0] a               -
      [1] a               [0]
      [2] b               [0], [1]

    [0] a
      out
        { outer { user { __typename id txs { __typename id } } __typename code } }

    [1] a   after [0]
      merge
        outer.user.txs.@
      in
        ... on Transaction { __typename id }
      out
        ... on Transaction { amount(code: $__context_0) }
      context
        $__context_0 = outer { code }

    [2] b   after [0], [1]
      merge
        outer.user
      in
        ... on User { __typename id txs { amount } }
      out
        ... on User { total }
    ");
}

#[test]
fn context_is_unsatisfiable_without_an_ancestor_or_a_resolvable_selection() {
    // the fast planner plans these, the spots show what it can't get
    let mut plans = String::new();
    for query in [
        // no ancestor with the context
        "{ transaction { amount } }",
        // nearest ancestor can't resolve the selection
        "{ broken { txs { amount } } }",
        // no fallback to a farther ancestor
        "{ users { broken { txs { amount } } } }",
    ] {
        let plan = build_query_plan_with_defaults(
            "fixture/tests/context-edge-cases.supergraph.graphql",
            parse_operation(query),
        )
        .unwrap();

        plans.push_str(&format!(
            "{plan}
"
        ));
    }
    insta::assert_snapshot!(plans, @r"
    needs the full planner: 1 spots (1 distinct)
      @fromContext with no ancestor that sets the context at Transaction.amount

    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        { transaction { __typename id } }

    [1] a   after [0]
      merge
        transaction
      in
        ... on Transaction { __typename id }
      out
        ... on Transaction { amount(code: $contextualArgument_23_0) }

    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        { broken { txs { __typename id } __typename } }

    [1] a   after [0]
      merge
        broken.txs.@
      in
        ... on Transaction { __typename id }
      out
        ... on Transaction { amount(code: $__context_0) }
      context
        $__context_0 = broken { currency }

    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        { users { broken { txs { __typename id } __typename } } }

    [1] a   after [0]
      merge
        users.@.broken.txs.@
      in
        ... on Transaction { __typename id }
      out
        ... on Transaction { amount(code: $__context_0) }
      context
        $__context_0 = users.@.broken { currency }
    ");
}

#[test]
fn context_requires_a_locally_resolvable_entity_key() {
    let supergraph = read_supergraph("fixture/tests/context-edge-cases.supergraph.graphql");
    let transaction =
        r#"type Transaction @join__type(graph: A, key: "id") @join__type(graph: B, key: "id")"#;
    // the fast planner plans these, the spots show what it can't get
    let mut plans = String::new();
    for supergraph in [
        // no key
        supergraph.replace(
            transaction,
            "type Transaction @join__type(graph: A) @join__type(graph: B)",
        ),
        // non-resolvable key
        supergraph.replace(
            transaction,
            r#"type Transaction @join__type(graph: A, key: "id", resolvable: false) @join__type(graph: B, key: "id", resolvable: false)"#,
        ),
        // key field is external
        supergraph.replace(
            "id: ID!\n    base:",
            "id: ID! @join__field(graph: A, external: true) @join__field(graph: B, external: true)\n    base:",
        ),
    ] {
        let plan = build_query_plan_from_sdl(
            &supergraph,
            parse_operation("{ users { txs { amount } } }"),
            Default::default(),
            Default::default(),
        )
        .unwrap();

        plans.push_str(&format!("{plan}
"));
    }
    insta::assert_snapshot!(plans, @r"
    needs the full planner: 1 spots (1 distinct)
      no usable key at Transaction.amount

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { users { txs { __typename } __typename currency } }

    needs the full planner: 1 spots (1 distinct)
      no usable key at Transaction.amount

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { users { txs { __typename } __typename currency } }

    needs the full planner: 1 spots (1 distinct)
      no usable key at Transaction.amount

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { users { txs { __typename } __typename currency } }
    ");
}

fn plan_composed(fixture: &str, query: &str) -> Result<String, Box<dyn Error>> {
    Ok(build_query_plan_with_defaults(
        &format!("fixture/tests/{fixture}.supergraph.graphql"),
        parse_operation(query),
    )?
    .to_string())
}

#[test]
fn requires_selection_that_sets_its_own_context() -> Result<(), Box<dyn Error>> {
    // `b` requires `offer { value }`, and `value` reads the context of `plan`, which is the
    // parent of the requiring field
    let plan = plan_composed("context-with-directives", "{ plan { discount } }")?;
    insta::assert_snapshot!(plan, @r"
    fetches
      fetch               after
      [0] a               -
      [1] a               [0]
      [2] b               [0], [1]

    [0] a
      out
        { plan { __typename tier id offer { __typename id } } }

    [1] a   after [0]
      merge
        plan.offer
      in
        ... on Offer { __typename id }
      out
        ... on Offer { value(tier: $__context_0) }
      context
        $__context_0 = plan { tier }

    [2] b   after [0], [1]
      merge
        plan
      in
        ... on Plan { __typename id offer { value } }
      out
        ... on Plan { discount }
    ");
    // the client selects the same contextual field the requirement selects
    let plan = plan_composed(
        "context-with-directives",
        "{ plan { discount offer { value } } }",
    )?;
    insta::assert_snapshot!(plan, @r"
    fetches
      fetch               after
      [0] a               -
      [1] a               [0]
      [2] b               [0], [1]

    [0] a
      out
        { plan { offer { __typename id } __typename tier id offer { __typename id } } }

    [1] a   after [0]
      alias _e0
        merge
          plan.offer
        in
          ... on Offer { __typename id }
        out
          ... on Offer { value(tier: $__context_0) }
        context
          $__context_0 = plan { tier }
      alias _e1
        merge
          plan.offer
        in
          ... on Offer { __typename id }
        out
          ... on Offer { value(tier: $__context_0) }
        context
          $__context_0 = plan { tier }

    [2] b   after [0], [1]
      merge
        plan
      in
        ... on Plan { __typename id offer { value } }
      out
        ... on Plan { discount }
    ");
    Ok(())
}

/// `wallet` sits on the `Account` interface, so its `discount` is planned per account type, each
/// with a context variable that reads that type's `plan`. The `Member` call asks for `discount`,
/// the `Guest` one for `a3_discount: discount`. Merged, every wallet would get both, and a
/// `Member` wallet's `a3_discount` would read a `Guest` plan, `null` for it.
#[test]
fn per_type_contextual_fields_under_other_aliases_stay_apart() -> Result<(), Box<dyn Error>> {
    let document = parse_operation(
        r#"
        query ($v15: Boolean! = false, $v4: Boolean!, $v6: Boolean! = false) {
          accounts {
            ... @skip(if: $v15) {
              wallet {
                discount
                ... {
                  a3_discount: discount @skip(if: $v6)
                  discount @skip(if: $v4)
                }
              }
            }
          }
        }
        "#,
    );
    let query_plan = build_query_plan_with_defaults(
        "fixture/tests/context-interface-implementation.supergraph.graphql",
        document,
    )?;

    insta::assert_snapshot!(format!("{query_plan}"), @r"
    variables
      $v15: Boolean! = false, $v4: Boolean!, $v6: Boolean! = false

    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        {
          accounts {
            ... on Account @skip(if: $v15) {
              wallet {
                __typename
                ... on Wallet @skip(if: $v6) { __typename id }
                ... on Wallet @skip(if: $v4) { __typename id }
                id
              }
            }
            __typename
            ... on Member { __typename plan }
            ... on Guest { __typename plan }
          }
        }
      vars
        $v15, $v4, $v6

    [1] a   after [0]
      merge
        accounts.@.wallet
      in
        ... on Wallet { __typename id }
      out
        ... on Wallet {
          ... on Wallet @skip(if: $v15) {
            discount(plan: $__context_0)
            a3_discount: discount(plan: $__context_0) @skip(if: $v6)
            discount(plan: $__context_0) @skip(if: $v4)
          }
        }
      context
        $__context_0 = accounts.@ { plan }
      vars
        $v15, $v4, $v6
    ");

    Ok(())
}

/// `amountInUserCurrency` under `@include` and again under `@skip` reads the same `userCurrency`.
/// Merged into one call, both copies take the same context variable, with one each they'd be one
/// response key with other arguments, which the subgraph rejects.
#[test]
fn same_context_value_under_a_condition_shares_its_variable() -> Result<(), Box<dyn Error>> {
    let document = parse_operation(
        r#"
        query ($a: Boolean!, $b: Boolean!) {
          user {
            lastTransaction {
              ... @include(if: $a) {
                amountInUserCurrency
              }
              ... @skip(if: $b) {
                amountInUserCurrency
              }
            }
          }
        }
        "#,
    );
    let query_plan =
        build_query_plan_with_defaults("fixture/tests/context-cross.supergraph.graphql", document)?;

    insta::assert_snapshot!(format!("{query_plan}"), @r"
    variables
      $a: Boolean!, $b: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { user { __typename userCurrency { isoCode } id } }

    [1] b   after [0]
      merge
        user
      in
        ... on User { __typename id }
      out
        ... on User {
          lastTransaction {
            ... on Transaction @include(if: $a) { __typename id }
            ... on Transaction @skip(if: $b) { __typename id }
          }
          lastTransaction { amountInUserCurrency(currencyCode: $__context_0) }
        }
      context
        $__context_0 = user { userCurrency{isoCode} }
      vars
        $a, $b
    ");

    Ok(())
}

/// `foo` and `bar` read their context from `customer`, under `accounts @include(if: $a)`, so the
/// context fields go in `... on Customer @include(if: $a)` of the root fetch. `bar`'s context
/// reads `identifiers { wid }`, and `wid` needs another fetch into the same `identifiers`: its
/// path doesn't say it's in that fragment, and merging it in failed to find `customer.identifiers`.
#[test]
fn context_fields_under_a_conditional_field_merge_into_their_fragment() -> Result<(), Box<dyn Error>>
{
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-merged-arguments.supergraph.graphql",
        parse_operation(
            "query ($a: Boolean!) { customer { accounts @include(if: $a) { foo { id } bar { id } } } }",
        ),
    )?;
    insta::assert_snapshot!(plan.to_string(), @r"
    variables
      $a: Boolean!

    fetches
      fetch               after
      [0] b               -
      [1] a               [0]
      [2] c               [0]
      [3] d               [1], [2]

    [0] b
      out
        { customer { __typename identifiers { id5 __typename id id2 id3 } mid id } }

    [1] a   after [0]
      merge
        customer.identifiers
      in
        ... on Identifiers { __typename id id2 id3 }
      out
        ... on Identifiers { wid }

    [2] c   after [0]
      merge
        customer
      in
        ... on Customer { __typename id }
      out
        ... on Customer {
          accounts @include(if: $a) { __typename id }
          accounts @include(if: $a) { foo(ctx_id5: $__context_0, ctx_mid: $__context_1) { id } }
        }
      context
        $__context_0 = customer { identifiers{id5} }
        $__context_1 = customer { mid }
      vars
        $a

    [3] d   after [1], [2]
      merge
        customer.accounts
      in
        ... on Accounts { __typename id }
      out
        ... on Accounts { bar(ctx_wid: $__context_2) { id } }
      context
        $__context_2 = customer { identifiers{wid} }
    ");

    Ok(())
}

#[test]
fn context_set_on_a_union_is_set_by_its_members() -> Result<(), Box<dyn Error>> {
    let plan = build_query_plan_with_defaults(
        "fixture/tests/context-basic.supergraph.graphql",
        parse_operation("{ secondUsers { txs { id amount fromUnion } } }"),
    )?;
    insta::assert_snapshot!(format!("{}", plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        { secondUsers { txs { id __typename } __typename currency } }

    [1] a   after [0]
      merge
        secondUsers.@.txs.@
      in
        ... on Transaction { __typename id }
      out
        ... on Transaction { amount(code: $__context_0) fromUnion(code: $__context_1) }
      context
        $__context_0 = secondUsers.@ { currency }
        $__context_1 = secondUsers.@ { __typename ...on User{currency} ...on Other{currency} }
    ");
    Ok(())
}
