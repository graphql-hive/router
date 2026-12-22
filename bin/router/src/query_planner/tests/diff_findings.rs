use crate::query_planner::{
    tests::testkit::{build_query_plan_from_sdl, build_query_plan_with_defaults, init_logger},
    utils::parsing::parse_operation,
};
use std::error::Error;

fn plan(query: &str) -> Result<String, Box<dyn Error>> {
    init_logger();
    let plan = build_query_plan_with_defaults(
        "fixture/tests/diff-shapes.supergraph.graphql",
        parse_operation(query),
    )?;
    Ok(format!("{}", plan))
}

#[test]
fn reentered_query_with_only_other_subgraph_fields() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(plan("{ node { cField } }")?, @r"
    fetches
      fetch               after
      [0] a               -
      [1] c               [0]

    [0] a
      out
        { node { __typename } }

    [1] c   after [0]
      merge
        node
      out
        { cField }
    ");
    Ok(())
}

#[test]
fn reentered_query_through_a_named_fragment() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(plan("{ me { id } a0: node { ...X } } fragment X on Query { bField }")?, @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { me { id } a0: node { __typename } }

    [1] b   after [0]
      merge
        a0
      out
        { bField }
    ");
    Ok(())
}

#[test]
fn alias_named_like_a_key_field() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(plan("query($c0: Boolean!) { representations: nodes { ...F0 } representations: nodes { ...F1 } } fragment F0 on TypeA { id: name } fragment F1 on User { a2: name @skip(if: $c0) }")?, @r"
    variables
      $c0: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        {
          representations: nodes {
            ... on TypeA { id: name }
            __typename
            ... on User { __typename id_811c9dc5: id }
          }
        }

    [1] b   after [0]
      merge
        representations.@
      in
        ... on User { __typename id_811c9dc5: id }
      out
        ... on User { a2: name @skip(if: $c0) }
      vars
        $c0
    ");
    Ok(())
}

#[test]
fn requires_input_through_an_entity_under_a_condition() -> Result<(), Box<dyn Error>> {
    init_logger();
    let plan = build_query_plan_with_defaults(
        "fixture/tests/requires-entity-input-under-condition.supergraph.graphql",
        parse_operation("query($c0: Boolean!) { top { j @include(if: $c0) } }"),
    )?;
    insta::assert_snapshot!(format!("{}", plan), @r"
    variables
      $c0: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] c               [0], [1]

    [0] a
      out
        { top { __typename ... on Item @include(if: $c0) { __typename id p { __typename id } } } }
      vars
        $c0

    [1] b   after [0]
      merge
        top.p
      in
        ... on P { __typename id }
      out
        ... on P { ... on P @include(if: $c0) { s } }
      vars
        $c0

    [2] c   after [0], [1]
      merge
        top
      in
        ... on Item { __typename id p { s } }
      out
        ... on Item { j @include(if: $c0) }
      vars
        $c0
    ");
    Ok(())
}

#[test]
fn block_string_and_plain_string_merge() -> Result<(), Box<dyn Error>> {
    let q = r#"{ search(term: "x\"y") { id } search(term: """x"y""") { label } search(term: "\u0078\"y") { id } }"#;
    insta::assert_snapshot!(plan(q)?, @r#"
    fetches
      fetch               after
      [0] b               -
      [1] a               [0]

    [0] b
      out
        { search(term: "x\"y") { id __typename } }

    [1] a   after [0]
      merge
        search.@
      in
        ... on Item { __typename id }
      out
        ... on Item { label }
    "#);
    Ok(())
}

#[test]
fn block_string_goes_out_plain() -> Result<(), Box<dyn Error>> {
    let q = r#"query($c: Boolean!) { search(term: "x") { id } search(term: """x""") @include(if: $c) { id } }"#;
    insta::assert_snapshot!(plan(q)?, @r#"
    variables
      $c: Boolean!

    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { search(term: "x") { ..._s2 } search(term: "x") @include(if: $c) { ..._s2 } }
        fragment _s2 on Item { id }
      vars
        $c
    "#);
    Ok(())
}

// the last word of one argument (a variable, an enum value) and the next argument's
// name are two tokens: `a:$x yz:$n` isn't `a:$xy z:$n`
#[test]
fn argument_entries_keep_apart() -> Result<(), Box<dyn Error>> {
    let q = r#"query($x: Int, $xy: Int, $n: Int) {
      left: me { count(filter: {a: $x, yz: $n}) }
      right: me { count(filter: {a: $xy, z: $n}) }
      e1: me { count(filter: {e: A, fz: 1}) }
      e2: me { count(filter: {e: Af, z: 1}) }
      t1: me { count(a: $x, yz: $n) }
      t2: me { count(a: $xy, z: $n) }
    }"#;
    insta::assert_snapshot!(plan(q)?, @r"
    variables
      $x: Int, $xy: Int, $n: Int

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        {
          left: me { count(filter: {a: $x, yz: $n}) }
          right: me { count(filter: {a: $xy, z: $n}) }
          e1: me { count(filter: {e: A, fz: 1}) }
          e2: me { count(filter: {e: Af, z: 1}) }
          t1: me { count(a: $x, yz: $n) }
          t2: me { count(a: $xy, z: $n) }
        }
      vars
        $x, $xy, $n
    ");
    Ok(())
}

// a spread of a fragment that came out empty, inside an inline fragment: the field still
// gets `__typename` (`a0: node {}` isn't valid)
#[test]
fn reentered_query_through_a_fragment_in_an_inline_fragment() -> Result<(), Box<dyn Error>> {
    let q = "{ me { id } a0: node { ... on Query { ...X } } } fragment X on Query { bField }";
    insta::assert_snapshot!(plan(q)?, @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { me { id } a0: node { __typename } }

    [1] b   after [0]
      merge
        a0
      out
        { bField }
    ");
    let q = "query($c: Boolean!) { me { id } a0: node { ... on Query @include(if: $c) { ...X } } } fragment X on Query { bField }";
    insta::assert_snapshot!(plan(q)?, @r"
    variables
      $c: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { me { id } a0: node { __typename } }

    [1] b   after [0]
      merge
        a0
      out
        { ... @include(if: $c) { bField } }
      vars
        $c
    ");
    Ok(())
}

/// `@defer(if: $c)` at the root: the deferred copy only when `$c`, and the fields in the primary
/// fetch unless `$c`. Before, the deferred fetch ran either way, an extra request when `$c` is
/// false
#[test]
fn root_defer_if_goes_in_the_primary_fetch_when_off() -> Result<(), Box<dyn Error>> {
    let q = r#"query Op($c: Boolean!) { aField ... @defer(if: $c) { me { handle } } }"#;
    insta::assert_snapshot!(plan(q)?, @r"
    fetches
      fetch               after
      [0] a               -
      [1] a               -

    [0] a
      defer
        [0] at (root)
      out
        { ... @include(if: $__none_1) { me { handle } } }

    [1] a
      out
        { aField ... @include(if: $__none_0) { me { handle } } }
    ");
    Ok(())
}

/// A named fragment on `User` spread with `@defer` at a `Node` list is deferred like
/// `... on User @defer { }` would be. Before, its fields went into the primary fetch
#[test]
fn deferred_spread_narrowing_an_interface() -> Result<(), Box<dyn Error>> {
    let q = r#"query Op { a0: nodes { id ...FH @defer } } fragment FH on User { handle }"#;
    insta::assert_snapshot!(plan(q)?, @r"
    fetches
      fetch               after
      [0] a               -
      [1] a               [0]

    [0] a
      out
        { a0: nodes { id ... on User { __typename id } __typename } }

    [1] a   after [0]
      defer
        [0] at a0.@
      merge
        a0.@
      in
        ... on User { __typename id }
      out
        ... on User { handle }
    ");
    Ok(())
}

/// `rows` comes from A and B, `Row` has no key. The deferred copy asks for B's `y`: the primary
/// fetch to A can't get it (no key to jump with), so it gets a root fetch of its own to B. Before,
/// it went into the primary fetch and planning failed
#[test]
fn deferred_root_field_another_subgraph_resolves() -> Result<(), Box<dyn Error>> {
    init_logger();
    let q = r#"{ rows(n: 1) { x } ... @defer { rows(n: 1) { y } } }"#;
    let plan = build_query_plan_with_defaults(
        "fixture/tests/defer-keyless-root-field.supergraph.graphql",
        parse_operation(q),
    )?;
    insta::assert_snapshot!(format!("{}", plan), @r"
    fetches
      fetch               after
      [0] b               -
      [1] a               -

    [0] b
      defer
        [0] at (root)
      out
        { rows(n: 1) { y } }

    [1] a
      out
        { rows(n: 1) { x } }
    ");
    Ok(())
}

/// `credit` is an `Account` entity field. The Guest copy is in the primary part, the Admin copy
/// is deferred: the primary's entity call has it already, so the Admin objects go in with the
/// Guests. Before, the deferred copy counted as fetched and the Admins got `null`
#[test]
fn deferred_copy_for_other_objects_of_a_fetched_entity_field() -> Result<(), Box<dyn Error>> {
    let q =
        r#"{ accounts { title ... on Admin @defer { a1: credit } ... on Guest { a1: credit } } }"#;
    insta::assert_snapshot!(plan(q)?, @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { accounts { title ... on Admin { __typename id } ... on Guest { __typename id } __typename } }

    [1] b   after [0]
      merge
        accounts.@
      in
        ... on Guest { __typename id } ... on Admin { __typename id }
      out
        ... on Account { a1: credit }
    ");
    let named = r#"{ accounts { title ...F0 @defer ...F1 } } fragment F0 on Admin { a1: credit } fragment F1 on Guest { a1: credit }"#;
    insta::assert_snapshot!(plan(named)?, @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { accounts { title ... on Admin { __typename id } ... on Guest { __typename id } __typename } }

    [1] b   after [0]
      merge
        accounts.@
      in
        ... on Guest { __typename id } ... on Admin { __typename id }
      out
        ... on Account { a1: credit }
    ");
    Ok(())
}

/// A nested `@defer` in a root `@defer(if:)`: its entity fetch waits on the deferred root fetch,
/// so the fragment keeps its own root fetch, run whichever way `$c` goes
#[test]
fn root_defer_if_with_a_nested_defer_keeps_its_root_fetch() -> Result<(), Box<dyn Error>> {
    let q =
        r#"query Op($c: Boolean!) { ... @defer(if: $c) { users { ... on User @defer { bio } } } }"#;
    insta::assert_snapshot!(plan(q)?, @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      defer
        [0] at (root)
      out
        { users { __typename id } }

    [1] b   after [0]
      defer
        [1] at users.@
      merge
        users.@
      in
        ... on User { __typename id }
      out
        ... on User { bio }
    ");
    Ok(())
}

fn plan_gaps(query: &str) -> Result<String, Box<dyn Error>> {
    init_logger();
    let plan = build_query_plan_with_defaults(
        "fixture/tests/defer-gaps.supergraph.graphql",
        parse_operation(query),
    )?;
    Ok(format!("{}", plan))
}

/// `@defer(if: $v)` below the root with a `@defer` nested in it: the nested fetch waited on
/// the not-deferred copy's fetch, which doesn't run when `$v`, and `likes` came back null
#[test]
fn defer_if_with_a_nested_defer_keeps_the_nested_fetch_behind_its_parent(
) -> Result<(), Box<dyn Error>> {
    let q = "query($v: Boolean!) { me { id ... @defer(if: $v) { posts { id ... @defer { likes } } } } }";
    insta::assert_snapshot!(plan(q)?, @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] a               [1]

    [0] a
      out
        { me { id __typename } }

    [1] b   after [0]
      defer
        [0] at me
      merge
        me
      in
        ... on User { __typename id }
      out
        ... on User { posts { id __typename } }

    [2] a   after [1]
      defer
        [1] at me.posts.@
      merge
        me.posts.@
      in
        ... on Post { __typename id }
      out
        ... on Post { likes }
    ");
    Ok(())
}

/// a deferred `@requires` field the primary part fetches for other objects only: Admins
/// weren't sent to that fetch
#[test]
fn deferred_requires_field_fetched_for_other_objects() -> Result<(), Box<dyn Error>> {
    let q = "{ accounts { title ... on Admin @defer { credit } ... on Guest { credit } } }";
    insta::assert_snapshot!(plan_gaps(q)?, @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] b               [0]

    [0] a
      out
        {
          accounts {
            title
            ... on Admin { __typename id tier }
            ... on Guest { __typename id tier }
            __typename
          }
        }

    [1] b   after [0]
      defer
        [0] at accounts.@
      merge
        accounts.@
      in
        ... on Admin { __typename id tier }
      out
        ... on Account { credit }

    [2] b   after [0]
      merge
        accounts.@
      in
        ... on Guest { __typename id tier }
      out
        ... on Account { credit }
    ");
    Ok(())
}

/// a deferred list field another object's entity fetch has: Admins go into that fetch
#[test]
fn deferred_list_field_fetched_for_other_objects() -> Result<(), Box<dyn Error>> {
    let q = "{ accounts { title ... on Admin @defer { items { price } } ... on Guest { items { id } } } }";
    insta::assert_snapshot!(plan_gaps(q)?, @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] a               [1]

    [0] a
      out
        { accounts { title ... on Admin { __typename id } ... on Guest { __typename id } __typename } }

    [1] b   after [0]
      merge
        accounts.@
      in
        ... on Guest { __typename id } ... on Admin { __typename id }
      out
        ... on Account { items { id __typename } }

    [2] a   after [1]
      defer
        [0] at accounts.@
      merge
        accounts.@.items.@
      in
        ... on Item { __typename id }
      out
        ... on Item { price }
    ");
    Ok(())
}

/// the primary's subgraph keys `Row`, but the deferred field's subgraph has no key for it:
/// planning failed
#[test]
fn deferred_root_field_its_subgraph_cant_be_keyed_into() -> Result<(), Box<dyn Error>> {
    let q = "{ rows(n: 1) { x } ... @defer { rows(n: 1) { y } } }";
    insta::assert_snapshot!(plan_gaps(q)?, @r"
    fetches
      fetch               after
      [0] b               -
      [1] a               -

    [0] b
      defer
        [0] at (root)
      out
        { rows(n: 1) { y } }

    [1] a
      out
        { rows(n: 1) { x } }
    ");
    Ok(())
}

/// a deferred named fragment on an interface narrowing another interface: planned like the
/// inline fragment, deferred (it went out with the primary part)
#[test]
fn deferred_spread_on_an_interface_narrowing_an_interface() -> Result<(), Box<dyn Error>> {
    let inline = plan_gaps("{ nodes { id ... on Named @defer { name } } }")?;
    for q in [
        "{ nodes { id ...F @defer } } fragment F on Named { name }",
        "{ nodes { id ... @defer { ...F } } } fragment F on Named { name }",
    ] {
        assert_eq!(plan_gaps(q)?, inline, "{q}");
    }
    insta::assert_snapshot!(inline, @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { nodes { id ... on Named { __typename ... on User { __typename id } } __typename } }

    [1] b   after [0]
      defer
        [0] at nodes.@
      merge
        nodes.@
      in
        ... on User { __typename id }
      out
        ... on User { name }
    ");
    Ok(())
}

/// `box` is a `BoxA` under `ThingA` and a `BoxB` under `ThingB`: the primary's entity fetch
/// for `ThingB`'s items took the deferred `ThingA` part's `stock` too, but its path kept
/// `ThingB`'s type condition, so `ThingA`'s items weren't sent and `stock` came back null
#[test]
fn deferred_field_fetched_for_another_type_condition() -> Result<(), Box<dyn Error>> {
    let q = "{ things { ... on ThingA @defer { box { item { stock rating } } } ... on ThingB { box { item { stock } } } } }";
    insta::assert_snapshot!(plan_gaps(q)?, @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] b               [0]

    [0] a
      out
        {
          things {
            ... on ThingA { box { item { ..._s7 } } }
            ... on ThingB { box { item { ..._s7 } } }
            __typename
          }
        }
        fragment _s7 on Item { __typename id }

    [1] b   after [0]
      defer
        [0] at things.@|[ThingA].box.item
      merge
        things.@|[ThingA].box.item
      in
        ... on Item { __typename id }
      out
        ... on Item { rating }

    [2] b   after [0]
      merge
        things.@.box.item
      in
        ... on Item { __typename id }
      out
        ... on Item { stock }
    ");
    Ok(())
}

/// a root `... @defer` with a field the primary has: the deferred `ok` is planned right in the
/// primary's fetch, and its @requires (`part` here, `weight` through `Part`'s key) had no
/// place to go below `part`: planning failed
#[test]
fn deferred_root_field_in_the_primary_with_requires_through_a_hop() -> Result<(), Box<dyn Error>> {
    let q = "{ crates { id } ... @defer { crates { ok } } }";
    insta::assert_snapshot!(plan_gaps(q)?, @r"
    fetches
      fetch               after
      [0] b               -
      [1] a               [0]
      [2] b               [0], [1]

    [0] b
      out
        { crates { id part { __typename id } __typename } }

    [1] a   after [0]
      defer
        [0] at (root)
      merge
        crates.@.part
      in
        ... on Part { __typename id }
      out
        ... on Part { weight }

    [2] b   after [0], [1]
      defer
        [0] at (root)
      merge
        crates.@
      in
        ... on Crate { __typename id part { weight } }
      out
        ... on Crate { ok }
    ");
    Ok(())
}

/// `Label` has no key: the deferred `label` was planned under the primary's `label` in `a`,
/// which doesn't have `code`, and there was no key to get it with: planning failed
#[test]
fn deferred_copy_of_a_keyless_field_the_primary_has_needs_another_subgraph(
) -> Result<(), Box<dyn Error>> {
    let q = "{ stores { label { text } ... @defer { label { code ... @defer { text } } } } }";
    insta::assert_snapshot!(plan_gaps(q)?, @r"
    fetches
      fetch               after
      [0] a               -
      [1] a               [0]
      [2] b               [0]

    [0] a
      out
        { stores { label { text } __typename id } }

    [1] a   after [0]
      defer
        [0] at stores.@
      merge
        stores.@
      in
        ... on Store { __typename id }
      out
        ... on Store { label { text } }

    [2] b   after [0]
      defer
        [0] at stores.@
      merge
        stores.@
      in
        ... on Store { __typename id }
      out
        ... on Store { label { code } }
    ");
    Ok(())
}

/// `crates` under `@skip` and again in a root `... @defer`, both with `... @defer { label }`:
/// the deferred copy's `label` went into the fetch below the skipped `crates`, so with the
/// condition true nothing fetched it. Now it waits for the deferred `crates` too
#[test]
fn nested_defer_under_a_skipped_list_and_its_deferred_copy() -> Result<(), Box<dyn Error>> {
    let q = "query($c: Boolean!) { crates @skip(if: $c) { id ... @defer { label } } ... @defer { crates { id ... @defer { label } } } }";
    insta::assert_snapshot!(plan_gaps(q)?, @r"
    variables
      $c: Boolean!

    fetches
      fetch               after
      [0] b               -
      [1] a               [0]

    [0] b
      out
        { crates @skip(if: $c) { ..._s2 } crates { ..._s2 } }
        fragment _s2 on Crate { id __typename }
      vars
        $c

    [1] a   after [0]
      defer
        [0] at crates.@
      merge
        crates.@
      in
        ... on Crate { __typename id }
      out
        ... on Crate { ... on Crate @skip(if: $c) { ..._u9 } ..._u9 }
        fragment _u9 on Crate { label }
      vars
        $c
    ");
    Ok(())
}

/// `crates { code }` and again in `... @defer(if: $c)`, and in a `... @defer` in that one:
/// the primary's `crates` has it all, so the deferred copies read it instead of fetching
/// `code` again through the key
#[test]
fn conditionally_deferred_copy_of_a_root_field_the_primary_has() -> Result<(), Box<dyn Error>> {
    let q = "query($c: Boolean!) { crates { code } ... @defer(if: $c) { crates { code } ... @defer { crates { code } } } }";
    insta::assert_snapshot!(plan_gaps(q)?, @r"
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { crates { code } }
    ");
    Ok(())
}

fn plan_in(fixture: &str, query: &str) -> Result<String, Box<dyn Error>> {
    init_logger();
    let plan = build_query_plan_with_defaults(
        &format!("fixture/tests/{fixture}.supergraph.graphql"),
        parse_operation(query),
    )?;
    Ok(format!("{}", plan))
}

/// The same list under two union members, deferred under one and plain under the other: the
/// plain copy gets a fetch of its own in the first part, not the deferred copy's
#[test]
fn list_deferred_under_one_union_member_and_plain_under_another() -> Result<(), Box<dyn Error>> {
    let q = "{ f_c93a83b5787a31ec { f_14c6fabbcbdbcbfe { ... on T_fbb829b3e30cef64 { f_7a0d06a5adfdabfe { ... on T_9916b49e31e27598 { ... @defer { f_661b4ebfe1fd4f84 { f_c6ae0608542b5f7c } } } } } ... on T_571d75d50e96de9c { f_7a0d06a5adfdabfe { ... on T_1f0128663d339ea7 { f_661b4ebfe1fd4f84 { f_c6ae0608542b5f7c } } } } } } }";
    insta::assert_snapshot!(plan_in("defer-union-lists", q)?, @r"
    fetches
      fetch                   after
      [0] g_b1002edc1deac73b  -
      [1] g_fb8c7d612a446970  [0]
      [2] g_fb8c7d612a446970  [0]

    [0] g_b1002edc1deac73b
      out
        {
          f_c93a83b5787a31ec {
            f_14c6fabbcbdbcbfe {
              ... on T_fbb829b3e30cef64 {
                f_7a0d06a5adfdabfe {
                  ... on T_9916b49e31e27598 { f_661b4ebfe1fd4f84 { ..._s10 } }
                  __typename
                }
              }
              ... on T_571d75d50e96de9c {
                f_7a0d06a5adfdabfe {
                  ... on T_1f0128663d339ea7 { f_661b4ebfe1fd4f84 { ..._s10 } }
                  __typename
                }
              }
              __typename
            }
          }
        }
        fragment _s10 on T_500814ecdfc937d2 { __typename f_891e20d3d0e58e07 }

    [1] g_fb8c7d612a446970   after [0]
      defer
        [0] at f_c93a83b5787a31ec.f_14c6fabbcbdbcbfe.@|[T_fbb829b3e30cef64].f_7a0d06a5adfdabfe.@|[T_9916b49e31e27598].f_661b4ebfe1fd4f84
      merge
        f_c93a83b5787a31ec.f_14c6fabbcbdbcbfe.@|[T_fbb829b3e30cef64].f_7a0d06a5adfdabfe.@|[T_9916b49e31e27598].f_661b4ebfe1fd4f84
      in
        ... on T_500814ecdfc937d2 { __typename f_891e20d3d0e58e07 }
      out
        ... on T_500814ecdfc937d2 { f_c6ae0608542b5f7c }

    [2] g_fb8c7d612a446970   after [0]
      merge
        f_c93a83b5787a31ec.f_14c6fabbcbdbcbfe.@|[T_571d75d50e96de9c].f_7a0d06a5adfdabfe.@|[T_1f0128663d339ea7].f_661b4ebfe1fd4f84
      in
        ... on T_500814ecdfc937d2 { __typename f_891e20d3d0e58e07 }
      out
        ... on T_500814ecdfc937d2 { f_c6ae0608542b5f7c }
    ");
    Ok(())
}

/// One response key with and without arguments under two union members, one copy in the
/// not-deferred side of `@defer(if:)`: its `@include` doesn't hide the clash, the two go to
/// fetches by typed path
#[test]
fn same_key_other_arguments_in_the_not_deferred_copy() -> Result<(), Box<dyn Error>> {
    let q = "query ($d: Boolean) { f_922b319783fe44b3 { ... on T_8811f18bde9cd8cb { f_661b4ebfe1fd4f84 { f_65c569bec4608171 { f_36b13dfbb5214d6e } } } ... on T_46d0195c96bf5f96 { f_661b4ebfe1fd4f84 { ... @defer(if: $d) { f_65c569bec4608171(a_55980370d4ecd02b: 1476000634) { f_36b13dfbb5214d6e } } } } } }";
    insta::assert_snapshot!(plan_in("defer-union-arguments", q)?, @r"
    fetches
      fetch                   after
      [0] g_b1002edc1deac73b  -
      [1] g_99fac573dbfe4cd7  [0]
      [2] g_99fac573dbfe4cd7  [0]

    [0] g_b1002edc1deac73b
      out
        {
          f_922b319783fe44b3 {
            ... on T_8811f18bde9cd8cb { f_661b4ebfe1fd4f84 { __typename f_891e20d3d0e58e07 } }
            ... on T_46d0195c96bf5f96 {
              f_661b4ebfe1fd4f84 {
                ... on T_500814ecdfc937d2 @include(if: $__none_0) { __typename f_891e20d3d0e58e07 }
                __typename
                f_891e20d3d0e58e07
              }
            }
            __typename
          }
        }

    [1] g_99fac573dbfe4cd7   after [0]
      defer
        [0] at f_922b319783fe44b3.@|[T_46d0195c96bf5f96].f_661b4ebfe1fd4f84
      merge
        f_922b319783fe44b3.@|[T_46d0195c96bf5f96].f_661b4ebfe1fd4f84
      in
        ... on T_500814ecdfc937d2 { __typename f_891e20d3d0e58e07 }
      out
        ... on T_500814ecdfc937d2 {
          ... on T_500814ecdfc937d2 @include(if: $__none_1) {
            f_65c569bec4608171(a_55980370d4ecd02b: 1476000634) { f_36b13dfbb5214d6e }
          }
        }

    [2] g_99fac573dbfe4cd7   after [0]
      alias _e0
        merge
          f_922b319783fe44b3.@|[T_8811f18bde9cd8cb].f_661b4ebfe1fd4f84
        in
          ... on T_500814ecdfc937d2 { __typename f_891e20d3d0e58e07 }
        out
          ... on T_500814ecdfc937d2 { f_65c569bec4608171 { ..._s22 } }
      alias _e1
        merge
          f_922b319783fe44b3.@|[T_46d0195c96bf5f96].f_661b4ebfe1fd4f84
        in
          ... on T_500814ecdfc937d2 { __typename f_891e20d3d0e58e07 }
        out
          ... on T_500814ecdfc937d2 {
            ... on T_500814ecdfc937d2 @include(if: $__none_0) {
              f_65c569bec4608171(a_55980370d4ecd02b: 1476000634) { ..._s22 }
            }
          }
      fragments
        fragment _s22 on T_c0a65c8eb47c4ad5 { f_36b13dfbb5214d6e }
    ");
    Ok(())
}

/// The same, with the copy that has arguments in a deferred fetch of its own: the two fetches
/// fill the same objects, so both go by typed path too
#[test]
fn same_key_other_arguments_in_another_deferred_fetch() -> Result<(), Box<dyn Error>> {
    let q = "query ($d: Boolean) { ... @defer { f_922b319783fe44b3 { ... on T_8811f18bde9cd8cb { f_661b4ebfe1fd4f84 { f_65c569bec4608171 { f_36b13dfbb5214d6e } } } ... on T_46d0195c96bf5f96 { f_661b4ebfe1fd4f84 { ... @defer(if: $d) { f_65c569bec4608171(a_55980370d4ecd02b: 1476000634) { ... @defer { f_36b13dfbb5214d6e } } } } } } } }";
    insta::assert_snapshot!(plan_in("defer-union-arguments", q)?, @r"
    fetches
      fetch                   after
      [0] g_b1002edc1deac73b  -
      [1] g_99fac573dbfe4cd7  [0]
      [2] g_99fac573dbfe4cd7  [0]

    [0] g_b1002edc1deac73b
      defer
        [0] at (root)
      out
        {
          f_922b319783fe44b3 {
            ... on T_8811f18bde9cd8cb { f_661b4ebfe1fd4f84 { ..._s5 } }
            ... on T_46d0195c96bf5f96 { f_661b4ebfe1fd4f84 { ..._s5 } }
            __typename
          }
        }
        fragment _s5 on T_500814ecdfc937d2 { __typename f_891e20d3d0e58e07 }

    [1] g_99fac573dbfe4cd7   after [0]
      defer
        [0] at (root)
      merge
        f_922b319783fe44b3.@|[T_8811f18bde9cd8cb].f_661b4ebfe1fd4f84
      in
        ... on T_500814ecdfc937d2 { __typename f_891e20d3d0e58e07 }
      out
        ... on T_500814ecdfc937d2 { f_65c569bec4608171 { f_36b13dfbb5214d6e } }

    [2] g_99fac573dbfe4cd7   after [0]
      defer
        [1] at f_922b319783fe44b3.@|[T_46d0195c96bf5f96].f_661b4ebfe1fd4f84
      merge
        f_922b319783fe44b3.@|[T_46d0195c96bf5f96].f_661b4ebfe1fd4f84
      in
        ... on T_500814ecdfc937d2 { __typename f_891e20d3d0e58e07 }
      out
        ... on T_500814ecdfc937d2 {
          f_65c569bec4608171(a_55980370d4ecd02b: 1476000634) { f_36b13dfbb5214d6e }
        }

    ");
    Ok(())
}

/// The primary's `crates` selects more than the `... @defer(if: $c)` copy, but all the copy
/// has: the copy reads the primary's `code` instead of fetching it again through the key
#[test]
fn conditionally_deferred_copy_of_part_of_a_root_field_the_primary_has(
) -> Result<(), Box<dyn Error>> {
    let q = "query($c: Boolean!) { crates { code part { id } } ... @defer(if: $c) { crates { code } } }";
    insta::assert_snapshot!(plan_gaps(q)?, @r"
    fetches
      fetch               after
      [0] b               -

    [0] b
      out
        { crates { code part { id } } ... @include(if: $__none_0) { crates { code } } }
    ");
    Ok(())
}

/// A deferred copy of a root field whose fragment is on a union member only another subgraph
/// has: `a` never sends a `Movie` there, so the copy has nothing to fetch and reads the
/// primary's `items`. It went out again, and the two `items` were laid over each other by
/// position
#[test]
fn deferred_copy_with_a_fragment_on_a_member_the_subgraph_lacks() -> Result<(), Box<dyn Error>> {
    init_logger();
    let q =
        "{ items { ... on Book { title } } ... @defer { items { ... on Movie @defer { name } } } }";
    let plan = build_query_plan_with_defaults(
        "fixture/tests/defer-foreign-union-member.supergraph.graphql",
        parse_operation(q),
    )?;
    insta::assert_snapshot!(format!("{plan}"), @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { items { ... on Book { title } __typename } }
    ");
    Ok(())
}

/// `... on Guest @defer { credit }` in a deferred copy of `accounts`: `credit` comes from the
/// `Account` interface object, through the interface's key. The copy reads the primary's
/// `accounts` instead of fetching it again (two reads of one list, laid over each other by
/// position)
#[test]
fn deferred_copy_with_an_interface_object_field_under_a_type_condition(
) -> Result<(), Box<dyn Error>> {
    let q = "{ accounts { credit ... on Guest { credit } } bField ... @defer { accounts { credit ... on Guest @defer { credit } } } }";
    insta::assert_snapshot!(plan(q)?, @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               -
      [2] b               [0]

    [0] a
      out
        { accounts { ... on Guest { __typename id } __typename id ... on Guest { __typename id } } }

    [1] b
      out
        { bField }

    [2] b   after [0]
      merge
        accounts.@
      in
        ... on Account { __typename id }
      out
        ... on Account { credit }
    ");
    Ok(())
}

/// A deferred copy of `a0: me` below the `@include` the primary's `a0: me` is under too: it
/// reads that one instead of fetching `me` again
#[test]
fn deferred_copy_of_a_root_field_below_the_same_include() -> Result<(), Box<dyn Error>> {
    let q = "query($c0: Boolean!) { me { rank } ... F0 @include(if: $c0) } fragment F0 on Query { a0: me { a1: handle rank } ... @defer { a0: me { a1: handle rank } } }";
    insta::assert_snapshot!(plan(q)?, @r"
    variables
      $c0: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] c               [0]

    [0] a
      out
        { me { __typename id } ... @include(if: $c0) { a0: me { a1: handle __typename id } } }
      vars
        $c0

    [1] c   after [0]
      alias _e0
        merge
          me
        in
          ... on User { __typename id }
        out
          ... on User { ..._u8 }
      alias _e1
        merge
          a0
        in
          ... on User { __typename id }
        out
          ... on User { ... on User @include(if: $c0) { ..._u8 } }
      fragments
        fragment _u8 on User { rank }
      vars
        $c0
    ");
    Ok(())
}

/// A condition spelled with comments and spacing is the same condition: the deferred copy
/// reads what the primary part fetches under it, same as when they're written alike
#[test]
fn deferred_copy_below_a_condition_spelled_another_way() -> Result<(), Box<dyn Error>> {
    let alike = "query($c0: Boolean!) { me { ... on User @include(if: $c0) { rank } } ... @defer { me { ... on User @include(if: $c0) { rank } } } }";
    let spelled = "query($c0: Boolean!) { me { ... on User @include(if: $c0) { rank } } ... @defer { me { ... on User @include( if: # c\n $c0) { rank } } } }";
    assert_eq!(plan(spelled)?, plan(alike)?);
    Ok(())
}

/// `rows` is split between A (`x`) and B (`y`), `Row` has no key. The deferred copy asks for
/// `y` only, which the primary part's piece to B has whole: it reads that, no second `rows`
/// read from B laid over the first by position
#[test]
fn deferred_root_field_a_split_off_piece_has_reads_it() -> Result<(), Box<dyn Error>> {
    init_logger();
    let q = r#"{ rows(n: 1) { x y } ... @defer { rows(n: 1) { y } } }"#;
    let plan = build_query_plan_with_defaults(
        "fixture/tests/defer-keyless-root-field.supergraph.graphql",
        parse_operation(q),
    )?;
    insta::assert_snapshot!(format!("{}", plan), @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               -

    [0] a
      out
        { rows(n: 1) { x } }

    [1] b
      out
        { rows(n: 1) { y } }
    ");
    Ok(())
}

/// `find: strictUsers` under `@skip(if: $c0)`, and again in `... @skip(if: $c1) @defer(if: $c2)`.
/// With `$c2` false the copy's data goes out with the primary's, and the copy had a request of
/// its own: two reads of the list, laid over each other by position. It goes in the primary's
/// request now, under its own condition, so the subgraph reads `strictUsers` once
#[test]
fn deferred_copy_of_a_root_field_under_other_conditions_shares_the_request(
) -> Result<(), Box<dyn Error>> {
    let q = "query($c0: Boolean!, $c1: Boolean!, $c2: Boolean!) { find: strictUsers @skip(if: $c0) { id handle } ... @skip(if: $c1) @defer(if: $c2) { find: strictUsers { score ... on User @defer { bio } } } }";
    insta::assert_snapshot!(plan(q)?, @r"
    variables
      $c0: Boolean!, $c1: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] b               [0]
      [3] c               [0], [1]

    [0] a
      out
        {
          find: strictUsers @skip(if: $c0) { id handle }
          ... @skip(if: $c1) { find: strictUsers { __typename id } }
        }
      vars
        $c0, $c1

    [1] b   after [0]
      defer
        [0] at (root)
      merge
        find.@
      in
        ... on User { __typename id }
      out
        ... on User { ... on User @skip(if: $c1) { bio } }
      vars
        $c1

    [2] b   after [0]
      defer
        [1] at find.@
      merge
        find.@
      in
        ... on User { __typename id }
      out
        ... on User { ... on User @skip(if: $c1) { bio } }
      vars
        $c1

    [3] c   after [0], [1]
      defer
        [0] at (root)
      merge
        find.@
      in
        ... on User { __typename id bio }
      out
        ... on User { ... on User @skip(if: $c1) { score } }
      vars
        $c1
    ");
    Ok(())
}

/// `rows` is split between A (`x`) and B (`y`), `Row` has no key, and the primary's copy is
/// under `@include`. The deferred copy needs both: neither subgraph can get it whole, but each
/// has part of it and reads `rows` for the primary anyway, so each part goes in that request.
/// A request of its own would read `rows` again, laid over the primary's by position
#[test]
fn deferred_copy_split_between_subgraphs_shares_their_requests() -> Result<(), Box<dyn Error>> {
    init_logger();
    let q = r#"query($c: Boolean!) { rows(n: 1) @include(if: $c) { x y } ... @defer { rows(n: 1) { x y } } }"#;
    let plan = build_query_plan_with_defaults(
        "fixture/tests/defer-keyless-root-field.supergraph.graphql",
        parse_operation(q),
    )?;
    insta::assert_snapshot!(format!("{}", plan), @r"
    variables
      $c: Boolean!

    fetches
      fetch               after
      [0] a               -
      [1] b               -

    [0] a
      out
        { rows(n: 1) @include(if: $c) { ..._s0 } rows(n: 1) { ..._s0 } }
        fragment _s0 on Row { x }
      vars
        $c

    [1] b
      out
        { ... @include(if: $c) { rows(n: 1) @include(if: $c) { ..._u10 } } rows(n: 1) { ..._u10 } }
        fragment _u10 on Row { y }
      vars
        $c
    ");
    Ok(())
}

/// A `@defer` in a `@defer`, both with `posts`, the outer one's under `@skip`: the inner copy
/// read `posts` in a request of its own, laid over the outer one's by position. It goes in the
/// outer block's request now, under its own condition: the inner block comes after it anyway
#[test]
fn nested_deferred_copy_of_a_root_field_shares_the_enclosing_request() -> Result<(), Box<dyn Error>>
{
    let q = "query($c1: Boolean!, $c2: Boolean!) { ... @defer { posts @skip(if: $c1) { id likes } ... @skip(if: $c2) @defer { posts { id likes } } } }";
    insta::assert_snapshot!(plan(q)?, @r"
    variables
      $c1: Boolean!, $c2: Boolean!

    fetches
      fetch               after
      [0] b               -
      [1] a               [0]
      [2] a               [0]

    [0] b
      defer
        [0] at (root)
      out
        { posts @skip(if: $c1) { ..._s2 } ... @skip(if: $c2) { posts { ..._s2 } } }
        fragment _s2 on Post { id __typename }
      vars
        $c1, $c2

    [1] a   after [0]
      defer
        [0] at (root)
      merge
        posts.@
      in
        ... on Post { __typename id }
      out
        ... on Post { ... on Post @skip(if: $c1) { likes } }
      vars
        $c1

    [2] a   after [0]
      defer
        [1] at (root)
      merge
        posts.@
      in
        ... on Post { __typename id }
      out
        ... on Post { ... on Post @skip(if: $c2) { likes } }
      vars
        $c2
    ");
    Ok(())
}

/// A field written under one union member and deferred under the other, with both members
/// returning one entity type: the fetch the first part has for it takes the other member's
/// objects too, and stays one fetch so they all get the field.
#[test]
fn field_plain_under_one_union_member_and_deferred_under_another() -> Result<(), Box<dyn Error>> {
    let q = "{ owner { ... on Shop { account { id tags email } } ... on Person { account { id tags ... @defer { email } } } } }";
    insta::assert_snapshot!(plan_in("defer-union-plain-and-deferred-field", q)?, @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { owner { ... on Shop { account { ..._s5 } } ... on Person { account { ..._s5 } } __typename } }
        fragment _s5 on Account { id __typename }

    [1] b   after [0]
      merge
        owner.account
      in
        ... on Account { __typename id }
      out
        ... on Account { tags email }
    ");
    Ok(())
}

/// `x` on `Q` needs `w` from another subgraph first, so `Q`'s `x` can come from a fetch of its
/// own. The deferred fetch below `x` then has two fetches its objects come from, and waits for
/// both: before, it waited for `P`'s only and went without `Q`'s objects.
#[test]
fn deferred_fetch_below_a_field_two_fetches_bring() -> Result<(), Box<dyn Error>> {
    let q = "{ items { id ... @defer { x { id ... @defer { y } } } } }";
    insta::assert_snapshot!(plan_in("defer-below-field-of-two-fetches", q)?, @r"
    fetches
      fetch               after
      [0] a               -
      [1] c               [0]
      [2] b               [0], [1]
      [3] d               [2]

    [0] a
      out
        { items { id __typename ... on P { __typename id } ... on Q { __typename id } } }

    [1] c   after [0]
      defer
        [0] at items.@
      merge
        items.@
      in
        ... on Q { __typename id }
      out
        ... on Q { w }

    [2] b   after [0], [1]
      defer
        [0] at items.@
      alias _e0
        merge
          items.@
        in
          ... on P { __typename id }
        out
          ... on P { x { ..._s13 } }
      alias _e1
        merge
          items.@
        in
          ... on Q { __typename id w }
        out
          ... on Q { x { ..._s13 } }
      fragments
        fragment _s13 on X { id __typename }

    [3] d   after [2]
      defer
        [1] at items.@.x
      merge
        items.@.x
      in
        ... on X { __typename id }
      out
        ... on X { y }
    ");
    Ok(())
}

/// A router-only directive on a field, fragment or spread doesn't make it another selection: the
/// copies merge just like without it, `@defer` copies included
#[test]
fn router_only_directives_dont_split_selections() -> Result<(), Box<dyn Error>> {
    let bare = plan(
        "query($c: Boolean!) { strictUsers { friends { profile { a @include(if: $c) } ... @defer { profile { a } } } } }",
    )?;
    let tagged = plan(
        "query($c: Boolean!) { strictUsers @audit { friends @audit(x: 1) { profile { a @audit(x: 2) @include(if: $c) } ... @defer @audit { profile @audit { a @audit(x: 1) } } } } }",
    )?;
    assert_eq!(bare, tagged);
    Ok(())
}

/// A deferred copy of a root field whose rest the primary gets from a fetch merged right at it
/// (`cField` comes from `c`'s root query under `node`): the copy reads the primary's data, no
/// fetches of its own
#[test]
fn deferred_root_field_reads_what_a_fetch_merged_at_it_brings() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(plan("{ node { cField aField } ... @defer { node { cField } } }")?, @r"
    fetches
      fetch               after
      [0] a               -
      [1] c               [0]

    [0] a
      out
        { node { aField } }

    [1] c   after [0]
      merge
        node
      out
        { cField }
    ");
    Ok(())
}

/// A deferred copy of a root field with an inline fragment the primary has too, written the
/// same: it reads the primary's data, no entity fetch for `level` again
#[test]
fn deferred_root_field_with_an_inline_fragment_reads_the_primary() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(plan("{ accounts { title ... on Admin { level } } ... @defer { accounts { title ... on Admin { level } } } }")?, @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { accounts { title ... on Admin { level } __typename } }
    ");
    Ok(())
}

/// Same with a fragment spread the primary has too
#[test]
fn deferred_root_field_with_a_spread_reads_the_primary() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(plan("{ accounts { title ...F } ... @defer { accounts { title ...F } } } fragment F on Admin { level }")?, @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { accounts { title ... on Admin { level } __typename } }
    ");
    Ok(())
}

/// In a mutation with more than one field, `rank` (no requirements) and `score` (needs `bio`
/// from `b` first) of the second field went to `c` in two requests: fetches never moved to a
/// later wave in such a mutation. They do now, within their own field: one request to `c`
#[test]
fn mutation_field_fetches_to_one_subgraph_wait_to_go_together() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(plan("mutation { x: m { bio } a5: m { a6: rank id: score } }")?, @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]
      [2] a               -
      [3] b               [2]
      [4] c               [2], [3]

    [0] a
      out
        { x: m { __typename id_811c9dc5: id } }
      mutation

    [1] b   after [0]
      merge
        x
      in
        ... on User { __typename id_811c9dc5: id }
      out
        ... on User { bio }

    [2] a
      out
        { a5: m { __typename id_811c9dc5: id } }
      mutation

    [3] b   after [2]
      merge
        a5
      in
        ... on User { __typename id_811c9dc5: id }
      out
        ... on User { bio }

    [4] c   after [2], [3]
      merge
        a5
      in
        ... on User { __typename id_811c9dc5: id bio }
      out
        ... on User { a6: rank id: score }
    ");
    Ok(())
}

/// `... @include(if: $c) @defer` at a position no subgraph can key (`Profile`): the deferred
/// fields stay in the parent's request, and lost the `@include` there, so they were fetched with
/// `$c` false too
#[test]
fn deferred_fields_kept_in_place_keep_their_condition() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(plan("query($c: Boolean!) { me { profile { b ... @include(if: $c) @defer { a } } } }")?, @r"
    variables
      $c: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { me { profile { b ... on Profile @include(if: $c) { a } } } }
      vars
        $c
    ");
    insta::assert_snapshot!(plan("query($c: Boolean!) { me { profile { b ...F @include(if: $c) @defer } } } fragment F on Profile { a }")?, @r"
    variables
      $c: Boolean!

    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { me { profile { b ... on Profile @include(if: $c) { a } } } }
      vars
        $c
    ");
    Ok(())
}

/// `a @include(if: $c)` next to a plain `a` in one selection: the plain one already fetches it
#[test]
fn conditional_leaf_next_to_the_plain_one_is_written_once() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(plan("query($c: Boolean!) { me { profile { a @include(if: $c) b a } } }")?, @r"
    fetches
      fetch               after
      [0] a               -

    [0] a
      out
        { me { profile { b a } } }
    ");
    Ok(())
}

/// The deferred `related` reads the context like the one next to it, so its own `related`
/// goes in the same entity fetch: below a field of the very unit it's planned as.
#[test]
fn deferred_field_holds_the_same_context_field_as_the_primary() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(plan_in(
        "context-entity-reuse",
        "{ store { featured {
            ... on Product @defer { related { related { __typename } } }
            related { __typename }
        } } }",
    )?, @r"
    fetches
      fetch               after
      [0] a               -
      [1] b               [0]

    [0] a
      out
        { store { featured { __typename id } __typename currency } }

    [1] b   after [0]
      merge
        store.featured
      in
        ... on Product { __typename id }
      out
        ... on Product {
          related(currency: $__context_0) {
            ..._s18
            related(currency: $__context_0) { ..._s18 }
            __typename
            id
          }
        }
      context
        $__context_0 = store { currency }
        fragment _s18 on Product { __typename }
    ");
    Ok(())
}

/// One subgraph, no context: `Product` has a key, the connection in between doesn't.
const CONNECTION: &str = r#"
schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION) {
  query: Query
}
directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
scalar join__FieldSet
scalar link__Import
enum join__Graph { PRODUCTS @join__graph(name: "products", url: "none") }
enum link__Purpose { SECURITY EXECUTION }
type Query @join__type(graph: PRODUCTS) { product: Product }
type Product @join__type(graph: PRODUCTS, key: "id") { id: ID! related: ProductConnection }
type ProductConnection @join__type(graph: PRODUCTS) { total: Int nodes: [Product] }
"#;

fn connection_plan(query: &str) -> Result<String, Box<dyn Error>> {
    Ok(build_query_plan_from_sdl(
        CONNECTION,
        parse_operation(query),
        Default::default(),
        Default::default(),
    )?
    .to_string())
}

/// `Card` is in the primary part and again below the field `Detail` adds to: the loop goes
/// through a fragment variant.
#[test]
fn deferred_fragment_spreads_the_fragment_it_reads_from() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(connection_plan(
        "{ product { ...Card ...Detail @defer } }
         fragment Card on Product { related { total } }
         fragment Detail on Product { related { nodes { ...Card } } }",
    )?, @r"
    fetches
      fetch               after
      [0] products        -

    [0] products
      out
        { product { related { ..._s5 nodes { related { ..._s5 } } } __typename id } }
        fragment _s5 on ProductConnection { total }
    ");
    Ok(())
}

/// The same with the selections written out: the loop goes through a shared selection.
#[test]
fn deferred_selection_holds_the_selection_it_reads_from() -> Result<(), Box<dyn Error>> {
    insta::assert_snapshot!(connection_plan(
        "{
          product { related { total } }
          product { ... @defer { related { nodes { related { total } } } } }
        }",
    )?, @r"
    fetches
      fetch               after
      [0] products        -

    [0] products
      out
        { product { related { ..._s4 nodes { related { ..._s4 } } } __typename id } }
        fragment _s4 on ProductConnection { total }
    ");
    Ok(())
}

/// Every fragment spreads the next one twice, so there are 2^40 ways down to the last one:
/// whether a subgraph has all of a deferred field is worked out once per fragment.
#[test]
fn deferred_chain_of_fragments_spread_twice_is_planned() -> Result<(), Box<dyn Error>> {
    let mut query = "{ product { ...F0 ... @defer { related { nodes { ...F0 } } } } }".to_string();
    for i in 0..40 {
        let next = i + 1;
        query += &format!(
            " fragment F{i} on Product {{ related {{ nodes {{
                ...F{next} ... @defer {{ related {{ nodes {{ ...F{next} }} }} }}
            }} }} }}"
        );
    }
    query += " fragment F40 on Product { related { total } }";
    assert!(connection_plan(&query)?.contains("total"));
    Ok(())
}

const STALE: &str = r#"
schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION) {
  query: Query
}
directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
scalar join__FieldSet
scalar link__Import
enum link__Purpose { SECURITY EXECUTION }
enum join__Graph {
  NODES @join__graph(name: "nodes", url: "none")
  USERS @join__graph(name: "users", url: "none")
  PLACES @join__graph(name: "places", url: "none")
  SCORES @join__graph(name: "scores", url: "none")
}
type Query @join__type(graph: NODES) { node: Node review: Review }
type Review @join__type(graph: NODES) { stars: Int owner: User }
union Node
  @join__type(graph: NODES)
  @join__unionMember(graph: NODES, member: "Post")
  @join__unionMember(graph: NODES, member: "Page") = Post | Page
type Post @join__type(graph: NODES) { owner: User }
type Page @join__type(graph: NODES) { owner: User }
type User @join__type(graph: NODES, key: "id") @join__type(graph: USERS, key: "id") {
  id: ID!
  name: String @join__field(graph: USERS)
  email: String @join__field(graph: USERS)
  profile: Profile @join__field(graph: USERS)
}
type Profile
  @join__type(graph: USERS, key: "id")
  @join__type(graph: PLACES, key: "id")
  @join__type(graph: SCORES, key: "id") {
  id: ID!
  city: String @join__field(graph: PLACES)
  zip: String @join__field(graph: PLACES)
  team: Team @join__field(graph: USERS) @join__field(graph: SCORES, external: true)
  score: Int @join__field(graph: SCORES, requires: "team { size }")
}
type Team
  @join__type(graph: USERS, key: "id")
  @join__type(graph: PLACES, key: "id")
  @join__type(graph: SCORES) {
  id: ID! @join__field(graph: USERS) @join__field(graph: PLACES)
  size: Int @join__field(graph: PLACES) @join__field(graph: SCORES, external: true)
}
"#;

fn stale_plan(query: &str) -> Result<String, Box<dyn Error>> {
    Ok(build_query_plan_from_sdl(
        STALE,
        parse_operation(query),
        Default::default(),
        Default::default(),
    )?
    .to_string())
}

/// `label` differs per type, so the fetches below `owner` are planned again, the deferred one
/// too: it doesn't go into the dropped fetch.
#[test]
fn deferred_field_below_a_clash_keeps_its_fetch() -> Result<(), Box<dyn Error>> {
    let plan = stale_plan(
        "{ node {
          ... on Post { owner { label: name profile { ... @defer { city } } } }
          ... on Page { owner { label: email } }
        } }",
    )?;
    assert!(plan.contains("city"), "{plan}");
    assert!(plan.contains("[0] at"), "{plan}");
    Ok(())
}

/// A deferred `@requires` field below two clashes: what it waits for is planned again too.
#[test]
fn deferred_requires_below_a_clash_waits_for_the_new_fetch() -> Result<(), Box<dyn Error>> {
    let plan = stale_plan(
        "{ node {
          ... on Post { owner { label: name profile { tag: city ... @defer { score } } } }
          ... on Page { owner { label: email profile { tag: zip } } }
        } }",
    )?;
    assert!(plan.contains("score") && plan.contains("size"), "{plan}");
    Ok(())
}
