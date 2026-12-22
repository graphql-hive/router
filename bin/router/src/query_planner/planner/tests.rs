// Tiny hand-written supergraphs. Every test also runs the ownership/coverage checks.

use super::{check, op, plan, print, schema};

const HEAD: &str = r#"
schema { query: Query mutation: Mutation }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
}
"#;

struct Out {
    ops: Vec<(String, u32, String)>, // (subgraph, wave, text)
    spots: usize,
    errors: Vec<String>,
    computed: usize,
    reused: usize,
}

fn run(sdl: &str, query: &'static str) -> Out {
    run_with(sdl, query, false)
}

/// `run`, planned for entity reuse on or off
fn run_with(sdl: &str, query: &'static str, entity_reuse: bool) -> Out {
    let src: &'static str = Box::leak(format!("{HEAD}{sdl}").into_boxed_str());
    let s = schema::load(src).unwrap();
    let o = op::parse(query, &s).unwrap();
    let p = plan::plan_with(&s, &o, entity_reuse);
    let reqs = print::requests(&p);
    let errors = check::run(&p, &reqs);
    let ops = reqs
        .iter()
        .map(|r| {
            (
                s.sg_names[r.sg as usize].to_string(),
                r.wave,
                r.text.clone(),
            )
        })
        .collect();
    Out {
        ops,
        spots: p.spots.len(),
        errors,
        computed: p.stats.frag_computed,
        reused: p.stats.frag_reused,
    }
}

const USERS: &str = r#"
type Query @join__type(graph: A) {
  users: [User] @join__field(graph: A)
  me: User @join__field(graph: A)
  team: Team @join__field(graph: A)
}
type Mutation @join__type(graph: A) @join__type(graph: B) {
  a: Int @join__field(graph: A)
  b: Int @join__field(graph: B)
}
type Team @join__type(graph: A) { lead: User }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  name: String @join__field(graph: A)
  reviews: [Review] @join__field(graph: B)
}
type Review @join__type(graph: B) { body: String }
"#;

#[test]
fn entity_jump() {
    let out = run(USERS, "{ users { name reviews { body } } }");
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(out.spots, 0);
    assert_eq!(out.ops.len(), 2);
    assert_eq!(out.ops[0].2, "{users{name __typename id}}");
    assert_eq!(out.ops[1].1, 1);
    assert_eq!(out.ops[1].2, "query($representations:[_Any!]!){_entities(representations:$representations){...on User{reviews{body}}}}");
}

#[test]
fn nested_key() {
    let sdl = r#"
type Query @join__type(graph: A) { users: [User] @join__field(graph: A) }
type Mutation @join__type(graph: A) { a: Int }
type Org @join__type(graph: A) @join__type(graph: B) { id: ID! }
type User @join__type(graph: A, key: "org { id } id") @join__type(graph: B, key: "org { id } id") {
  id: ID!
  org: Org
  name: String @join__field(graph: A)
  age: Int @join__field(graph: B)
}
"#;
    let out = run(sdl, "{ users { name age } }");
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(out.ops[0].2, "{users{name __typename org{id} id}}");
    assert!(out.ops[1].2.contains("...on User{age}"));
}

#[test]
fn fragment_reused_at_two_sites() {
    let q = "{ me { ...U } team { lead { ...U } } } fragment U on User { name reviews { body } }";
    let out = run(USERS, q);
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    // `{ ...U }` is the same written sub-selection at both sites, so it's planned
    // once as a piece and the fragment is only walked from that piece
    assert_eq!((out.computed, out.reused), (1, 0));
    // the fragment stays a fragment in A, keys are added inside it once
    assert_eq!(
        out.ops[0].2,
        "{me{...U} team{lead{...U}}} fragment U on User{name __typename id}"
    );
    // both paths go to B in the same wave: one request, one alias (same body)
    assert_eq!(out.ops.len(), 2);
    assert!(out.ops[1].2.starts_with("query($representations:[_Any!]!)"));
}

#[test]
fn interface_with_one_implementer_elsewhere() {
    let sdl = r#"
type Query @join__type(graph: A) { nodes: [Node] @join__field(graph: A) post: Post @join__field(graph: A) }
type Mutation @join__type(graph: A) { a: Int }
interface Node @join__type(graph: A) { id: ID! title: String }
type Post implements Node @join__type(graph: A, key: "id") @join__implements(graph: A, interface: "Node") {
  id: ID!
  title: String
}
type Video implements Node @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__implements(graph: A, interface: "Node") {
  id: ID!
  title: String @join__field(graph: B)
}
"#;
    let out = run(sdl, "{ nodes { id title } }");
    let reused = run(
        sdl,
        "{ post { ...N } nodes { ...N } } fragment N on Node { id title }",
    );
    assert!(reused.errors.is_empty(), "{:?}", reused.errors);
    // the Video key goes into the fragment because `nodes` needs it; `post` can't be a Video,
    // so no entity fetch at `post`
    assert_eq!(reused.ops.len(), 2, "{:?}", reused.ops);
    assert!(
        reused.ops[0]
            .2
            .ends_with("fragment N on Node{id ...on Post{title} ...on Video{__typename id}}"),
        "{}",
        reused.ops[0].2
    );
    let only_post = run(sdl, "{ post { ...N } } fragment N on Node { id title }");
    assert!(only_post.errors.is_empty(), "{:?}", only_post.errors);
    // nobody needs the Video key: it's not in the fragment, and no second request
    assert_eq!(only_post.ops.len(), 1, "{:?}", only_post.ops);
    assert!(
        !only_post.ops[0].2.contains("Video{__typename"),
        "{}",
        only_post.ops[0].2
    );
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    // id stays abstract, title splits: local for Post, from B for Video
    // __typename at an abstract position, so the reader can tell the object type
    assert_eq!(
        out.ops[0].2,
        "{nodes{id ...on Post{title} __typename ...on Video{__typename id}}}"
    );
    assert!(out.ops[1].2.contains("...on Video{title}"));
}

#[test]
fn mutation_keeps_order() {
    let out = run(USERS, "mutation { a b }");
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    let got: Vec<(&str, u32, &str)> = out
        .ops
        .iter()
        .map(|(s, w, t)| (s.as_str(), *w, t.as_str()))
        .collect();
    assert_eq!(got, vec![("a", 0, "mutation{a}"), ("b", 1, "mutation{b}")]);
}

const MUTATE: &str = r#"
type Query @join__type(graph: A) { q: Int }
type Mutation @join__type(graph: A) {
  create: Product!
  multiply: Int
}
type Product @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  name: String @join__field(graph: A)
  isExpensive: Boolean! @join__field(graph: B)
}
"#;

/// Two fields of one subgraph share a request only when the first one is done
/// in it: its entity call has to finish before the next field starts.
#[test]
fn mutation_field_joins_the_request_before_only_when_done_there() {
    let ops = |query| {
        let out = run(MUTATE, query);
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        out.ops
            .into_iter()
            .map(|(s, w, t)| format!("{s} {w} {t}"))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ops("mutation { create { id name } multiply }"),
        ["a 0 mutation{create{id name} multiply}"]
    );
    let split = ops("mutation { create { id isExpensive } multiply }");
    assert_eq!(split.len(), 3, "{split:?}");
    assert!(split[0].starts_with("a 0 mutation{create{"), "{split:?}");
    assert!(split[1].starts_with("b 1 "), "{split:?}");
    assert_eq!(split[2], "a 2 mutation{multiply}");
}

/// A guard that always passes, or a fragment with no directives, plans like the bare selection
#[test]
fn equivalent_forms_plan_the_same() {
    let ops = |sdl, query| {
        let out = run(sdl, query);
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        out.ops
    };
    // `@include(if: true)` next to `@defer` doesn't make a deferral of its own
    assert_eq!(
        ops(
            USERS,
            "{ me { ... @defer { reviews { body } } ... @defer { reviews { body } } } }"
        ),
        ops(
            USERS,
            "{ me { ... @defer @include(if: true) { reviews { body } } ... @defer { reviews { body } } } }"
        ),
    );
    // a mutation root key repeated in a bare fragment still runs once, next to the first copy
    assert_eq!(
        ops(
            MUTATE,
            "mutation($v: Boolean!) { create @skip(if: $v) { name } create { isExpensive } }"
        ),
        ops(
            MUTATE,
            "mutation($v: Boolean!) { ... { create @skip(if: $v) { name } create { isExpensive } } }"
        ),
    );
}

#[test]
fn skip_include_carried_into_entity_fetch() {
    let out = run(
        USERS,
        "query($x: Boolean!) { users { name ... @include(if: $x) { reviews { body } } } }",
    );
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert!(
        out.ops[1]
            .2
            .contains("...on User{...on User @include(if:$x){reviews{body}}}"),
        "{}",
        out.ops[1].2
    );
    assert!(out.ops[1].2.contains("$x:Boolean!"));
}

#[test]
fn field_include_carried_into_fetches_below() {
    // `t { u }` is there without the condition too: the fetches below the
    // conditional `t` (two hops: B, then C) still go under it
    const SDL: &str = r#"
type Query @join__type(graph: A) { t: T @join__field(graph: A) }
type T @join__type(graph: A, key: "k") @join__type(graph: B, key: "k") { k: ID! w: U @join__field(graph: B) }
type U @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") { id: ID! x: Int @join__field(graph: C) }
"#;
    let out = run(
        SDL,
        "query($v: Boolean!) { t { w { id } } t @include(if: $v) { w { x } } }",
    );
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(out.ops.len(), 3, "{:?}", out.ops);
    assert!(
        out.ops[1]
            .2
            .contains("...on T @include(if:$v){w{__typename id}}"),
        "{}",
        out.ops[1].2
    );
    assert!(
        out.ops[2].2.contains("...on U{...on U @include(if:$v){x}}"),
        "{}",
        out.ops[2].2
    );
}

#[test]
fn include_and_skip_on_one_variable_never_run() {
    let out = run(
        USERS,
        "mutation($b: Boolean!) { a @include(if: $b) @skip(if: $b) b }",
    );
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    let got: Vec<&str> = out.ops.iter().map(|(_, _, t)| t.as_str()).collect();
    assert_eq!(got, vec!["mutation{b}"]);
}

#[test]
fn several_operations_plan_the_named_one() {
    let src: &'static str = Box::leak(format!("{HEAD}{USERS}").into_boxed_str());
    let s = schema::load(src).unwrap();
    let doc = "query A($v: Int) @x { users { name } } fragment F on User { name } query B { users { ...F reviews { body } } }";
    assert!(op::parse(doc, &s).is_err());
    let o = op::parse_named(doc, &s, Some("B")).unwrap();
    assert!(o.vars.is_empty());
    let p = plan::plan(&s, &o);
    assert!(p.spots.is_empty());
    assert_eq!(p.fetches.len(), 2);
    assert!(op::parse_named(doc, &s, Some("C")).is_err());
}

#[test]
fn checker_catches_a_missing_key() {
    let src: &'static str = Box::leak(format!("{HEAD}{USERS}").into_boxed_str());
    let s = schema::load(src).unwrap();
    let o = op::parse("{ users { name reviews { body } } }", &s).unwrap();
    let mut p = plan::plan(&s, &o);
    // break the plan: drop the key the planner added
    let id = s.names.get("id").unwrap();
    for n in p.nodes.iter_mut() {
        if n.kind == plan::SelectionKind::Added(id) {
            n.kind = plan::SelectionKind::Added(s.typename);
        }
    }
    let errors = check::run(&p, &[]);
    assert!(errors.iter().any(|e| e.starts_with("key:")), "{errors:?}");
}

#[test]
fn checker_catches_a_dropped_field() {
    let src: &'static str = Box::leak(format!("{HEAD}{USERS}").into_boxed_str());
    let s = schema::load(src).unwrap();
    let o = op::parse("{ users { name reviews { body } } }", &s).unwrap();
    let mut p = plan::plan(&s, &o);
    let body = s.names.get("body").unwrap();
    for i in 0..p.nodes.len() {
        if let plan::SelectionKind::Field(fid) = p.nodes[i].kind {
            if o.fields[fid as usize].name == body {
                p.nodes[i].kind = plan::SelectionKind::Added(s.typename);
            }
        }
    }
    let errors = check::run(&p, &[]);
    assert!(
        errors.iter().any(|e| e.contains("Review.body dropped")),
        "{errors:?}"
    );
}

const SHIPPING: &str = r#"
type Query @join__type(graph: A) { users: [User] @join__field(graph: A) }
type Mutation @join__type(graph: A) { a: Int }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  name: String @join__field(graph: A)
  weight: Int @join__field(graph: C) @join__field(graph: B, external: true)
  shipping: Int @join__field(graph: B, requires: "weight")
}
"#;

#[test]
fn requires_from_a_third_subgraph() {
    // weight lives in C, shipping in B needs it: A, then C, then B
    let out = run(SHIPPING, "{ users { name shipping } }");
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(out.spots, 0);
    let got: Vec<(&str, u32)> = out.ops.iter().map(|(s, w, _)| (s.as_str(), *w)).collect();
    assert_eq!(got, vec![("a", 0), ("c", 1), ("b", 2)]);
    assert!(
        out.ops[1].2.contains("...on User{weight}"),
        "{}",
        out.ops[1].2
    );
    assert!(
        out.ops[2].2.contains("...on User{shipping}"),
        "{}",
        out.ops[2].2
    );
}

const NESTED_REQUIRES: &str = r#"
type Query @join__type(graph: A) { users: [User] @join__field(graph: A) }
type Mutation @join__type(graph: A) { a: Int }
type User @join__type(graph: A, key: "id") {
  id: ID!
  org: Org @join__field(graph: A)
  label: String @join__field(graph: A, requires: "org { size }")
}
type Org @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  size: Int @join__field(graph: B) @join__field(graph: A, external: true)
}
"#;

/// What a conditional field's @requires needs from the parent fetch is under its condition too
#[test]
fn required_path_keeps_the_field_condition() {
    let out = run(
        NESTED_REQUIRES,
        "query($v: Boolean!) { users { label @include(if: $v) } }",
    );
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(
        out.ops[0].2,
        "query($v:Boolean!){users{__typename ...on User @include(if:$v){__typename id org{__typename id}}}}"
    );
}

#[test]
fn required_path_keeps_the_field_condition_next_to_a_guarded_or_aliased_copy() {
    // the parent's own `org` has a condition or an alias: it doesn't fetch the key
    // for `label`, so the key path still goes under `label`'s condition
    for (q, want) in [
        (
            "query($v: Boolean!, $w: Boolean!) { users { org @include(if: $w) { id } label @include(if: $v) } }",
            "query($v:Boolean!,$w:Boolean!){users{org @include(if:$w){id} ...on User @include(if:$v){__typename id org{__typename id}}}}",
        ),
        (
            "query($v: Boolean!) { users { o: org { id } label @include(if: $v) } }",
            "query($v:Boolean!){users{o:org{id} ...on User @include(if:$v){__typename id org{__typename id}}}}",
        ),
    ] {
        let out = run(NESTED_REQUIRES, q);
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.ops[0].2, want, "{q}");
    }
}

const PARENT_REQUIRES: &str = r#"
type Query @join__type(graph: A) @join__type(graph: B) {
  t: T @join__field(graph: A) @join__field(graph: B)
}
type T @join__type(graph: A, key: "id") @join__type(graph: B) {
  id: ID
  n: Int! @join__field(graph: A, external: true) @join__field(graph: B)
  name: String! @join__field(graph: A, requires: "parent { n }")
  parent: T! @join__field(graph: A, external: true) @join__field(graph: B)
}
"#;

#[test]
fn root_owner_that_has_the_requires_input() {
    // `name` in A needs `parent { n }`, only B has it: the root field goes to B, then A
    let out = run(PARENT_REQUIRES, "{ t { name } }");
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(out.spots, 0);
    let got: Vec<(&str, u32)> = out.ops.iter().map(|(s, w, _)| (s.as_str(), *w)).collect();
    assert_eq!(got, vec![("b", 0), ("a", 1)]);
}

const MUTATE_REQUIRES: &str = r#"
type Query @join__type(graph: A) { q: Int }
type Mutation @join__type(graph: A) @join__type(graph: B) {
  touch: Int @join__field(graph: A) @join__field(graph: B)
  t: T @join__field(graph: A) @join__field(graph: B)
}
type T @join__type(graph: A, key: "id") @join__type(graph: B) {
  id: ID
  n: Int! @join__field(graph: A, external: true) @join__field(graph: B)
  name: String! @join__field(graph: A, requires: "parent { n }")
  parent: T! @join__field(graph: A, external: true) @join__field(graph: B)
}
"#;

#[test]
fn mutation_owner_is_scored_the_same_after_a_look_ahead() {
    // `touch` looks ahead at `t` and scores its owners, then `t` is scored again: the second
    // time its pieces are memoized, and A must still count the `parent { n }` it can't get
    for query in ["mutation { t { name } }", "mutation { touch t { name } }"] {
        let out = run(MUTATE_REQUIRES, query);
        assert!(out.errors.is_empty(), "{query}: {:?}", out.errors);
        assert_eq!(out.spots, 0, "{query}");
        let got: Vec<(&str, u32)> = out.ops.iter().map(|(s, w, _)| (s.as_str(), *w)).collect();
        assert_eq!(got, vec![("b", 0), ("a", 1)], "{query}");
    }
}

#[test]
fn requires_from_the_parent() {
    let sdl = SHIPPING.replace(
        "@join__field(graph: C) @join__field(graph: B, external: true)",
        "@join__field(graph: A) @join__field(graph: B, external: true)",
    );
    let out = run(&sdl, "{ users { name shipping } }");
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(out.ops.len(), 2);
    assert_eq!(out.ops[0].2, "{users{name __typename id weight}}");
}

#[test]
fn checker_catches_requires_missing_from_representation() {
    let src: &'static str = Box::leak(format!("{HEAD}{SHIPPING}").into_boxed_str());
    let s = schema::load(src).unwrap();
    let o = op::parse("{ users { name shipping } }", &s).unwrap();
    let mut p = plan::plan(&s, &o);
    assert!(check::run(&p, &[]).is_empty());
    for f in p.fetches.iter_mut() {
        for r in f.reps.iter_mut() {
            r.requiring_fields.clear();
        }
    }
    let errors = check::run(&p, &[]);
    assert!(
        errors.iter().any(|e| e.starts_with("requires:")),
        "{errors:?}"
    );
}

const SHOP: &str = r#"
type Query @join__type(graph: A) { me: User @join__field(graph: A) }
type Mutation @join__type(graph: A) { a: Int }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  best: Item @join__field(graph: A)
  rank: Int @join__field(graph: B) @join__field(graph: C)
  score: Int @join__field(graph: C)
  bio: String @join__field(graph: C)
  friend: User @join__field(graph: B)
}
type Item @join__type(graph: A, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  maker: User @join__field(graph: A)
  price: Int @join__field(graph: C)
}
"#;

#[test]
fn several_owners_pick_the_one_already_fetched() {
    // rank is in B and C; C is fetched for score anyway, so rank goes there
    let out = run(SHOP, "{ me { rank score } }");
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(out.spots, 0);
    assert_eq!(out.ops.len(), 2);
    assert_eq!(out.ops[1].0, "c");
    assert!(
        out.ops[1].2.contains("...on User{score rank}"),
        "{}",
        out.ops[1].2
    );
}

#[test]
fn delay_to_batch_merges_requests_to_one_subgraph() {
    // C is needed at wave 1 (me.bio) and wave 2 (me.friend.score, friend comes
    // from B). Nothing waits on the bio fetch, so it moves to wave 2 and the
    // two become one request.
    let out = run(SHOP, "{ me { bio friend { score } } }");
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    let c: Vec<u32> = out.ops.iter().filter(|o| o.0 == "c").map(|o| o.1).collect();
    assert_eq!(c, vec![2], "{:?}", out.ops);
    assert_eq!(out.ops.iter().map(|o| o.1).max(), Some(2));
}

#[test]
fn delay_to_batch_keeps_a_fetch_later_ones_can_copy_from() {
    // me.bio at wave 1 has what me.friend.bio at wave 2 asks for. With entity
    // reuse on it keeps its own wave, so the later one can copy the users it
    // already has; off, the two share one request.
    let query = "{ me { bio friend { bio } } }";
    for (reuse, waves) in [(true, vec![1, 2]), (false, vec![2])] {
        let out = run_with(SHOP, query, reuse);
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        let c: Vec<u32> = out.ops.iter().filter(|o| o.0 == "c").map(|o| o.1).collect();
        assert_eq!(c, waves, "reuse {reuse}: {:?}", out.ops);
        assert_eq!(out.ops.iter().map(|o| o.1).max(), Some(2));
    }
}

#[test]
fn checker_catches_a_missing_nested_key_field() {
    let sdl = r#"
type Query @join__type(graph: A) { users: [User] @join__field(graph: A) }
type Mutation @join__type(graph: A) { a: Int }
type Org @join__type(graph: A) @join__type(graph: B) { id: ID! }
type User @join__type(graph: A, key: "org { id } id") @join__type(graph: B, key: "org { id } id") {
  id: ID!
  org: Org
  age: Int @join__field(graph: B)
}
"#;
    let src: &'static str = Box::leak(format!("{HEAD}{sdl}").into_boxed_str());
    let s = schema::load(src).unwrap();
    let o = op::parse("{ users { age } }", &s).unwrap();
    let mut p = plan::plan(&s, &o);
    assert!(check::run(&p, &[]).is_empty());
    // break the plan: `org { id }` loses its `id`, the top-level `id` stays
    let (org, id) = (s.names.get("org").unwrap(), s.names.get("id").unwrap());
    let org_node = (0..p.nodes.len() as u32)
        .find(|&n| p.nodes[n as usize].kind == plan::SelectionKind::Added(org))
        .unwrap();
    let kids: Vec<u32> = p.children(org_node).collect();
    for k in kids {
        if p.nodes[k as usize].kind == plan::SelectionKind::Added(id) {
            p.nodes[k as usize].kind = plan::SelectionKind::Added(s.typename);
        }
    }
    let errors = check::run(&p, &[]);
    assert!(errors.iter().any(|e| e.starts_with("key:")), "{errors:?}");
}

const SHAPES: &str = r#"
type Query @join__type(graph: A) { shape: OnlyCircle @join__field(graph: A) }
type Mutation @join__type(graph: A) { a: Int }
union OnlyCircle @join__type(graph: A) @join__unionMember(graph: A, member: "Circle") = Circle
interface Shape @join__type(graph: A) { id: ID! inner: Inner }
interface Inner @join__type(graph: A) { id: ID! }
type Circle implements Shape @join__type(graph: A) @join__implements(graph: A, interface: "Shape") { id: ID! r: Int inner: Ring }
type Square implements Shape @join__type(graph: A) @join__implements(graph: A, interface: "Shape") { id: ID! side: Int inner: Box }
type Ring implements Inner @join__type(graph: A) @join__implements(graph: A, interface: "Inner") { id: ID! }
type Box implements Inner @join__type(graph: A) @join__implements(graph: A, interface: "Inner") { id: ID! w: Int }
"#;

#[test]
fn branches_the_site_rules_out_are_dropped() {
    // the union only holds Circle, so the Square branches are dead, written
    // inline or in a fragment, and so is the Box branch under `inner`
    let inline = run(
        SHAPES,
        "{ shape { ... on Shape { id ... on Square { side } ... on Circle { r } } } }",
    );
    assert!(inline.errors.is_empty(), "{:?}", inline.errors);
    assert!(!inline.ops[0].2.contains("side"), "{}", inline.ops[0].2);
    assert!(inline.ops[0].2.contains("r}"), "{}", inline.ops[0].2);
    let frag = run(SHAPES, "{ shape { ...S } } fragment S on Shape { id ... on Square { side } inner { id ... on Box { w } } }");
    assert!(frag.errors.is_empty(), "{:?}", frag.errors);
    assert!(
        !frag.ops[0].2.contains("side") && !frag.ops[0].2.contains(" w"),
        "{}",
        frag.ops[0].2
    );
}

const OVERRIDE: &str = r#"
type Query @join__type(graph: A) @join__type(graph: B) {
  me: User @join__field(graph: A, overrideLabel: "move") @join__field(graph: B, override: "a", overrideLabel: "move")
}
type Mutation @join__type(graph: A) { a: Int }
type User @join__type(graph: A) @join__type(graph: B) { id: ID! }
"#;

#[test]
fn override_label_picks_the_owner() {
    // label off: the overridden subgraph keeps the field; on: the overriding one
    let off = run(OVERRIDE, "{ me { id } }");
    assert_eq!((off.spots, off.ops[0].0.as_str()), (0, "a"));
    let src: &'static str = Box::leak(format!("{HEAD}{OVERRIDE}").into_boxed_str());
    let s = schema::load_with(src, vec!["move"]).unwrap();
    let o = op::parse("{ me { id } }", &s).unwrap();
    let p = plan::plan(&s, &o);
    let reqs = print::requests(&p);
    assert_eq!((p.spots.len(), s.sg_names[reqs[0].sg as usize]), (0, "b"));
}

#[test]
fn graph_enum_after_the_types() {
    // supergraphs printed in alphabetical order name graphs before defining them
    let src = r#"
schema { query: Query mutation: Mutation }
type Mutation @join__type(graph: A) { a: Int }
type Query @join__type(graph: A) { me: User @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") { id: ID! name: String @join__field(graph: B) }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
"#;
    let s = schema::load(src).unwrap();
    let o = op::parse("{ me { name } }", &s).unwrap();
    let p = plan::plan(&s, &o);
    let reqs = print::requests(&p);
    assert!(p.spots.is_empty());
    assert_eq!(reqs.len(), 2);
    assert!(check::run(&p, &reqs).is_empty());
}

#[test]
fn provides_keeps_fields_local() {
    // `products` provides `cat { name }`: A answers it, though B owns Cat.name
    let sdl = r#"
type Query @join__type(graph: A) { products: [Product] @join__field(graph: A, provides: "cat { name }") }
type Mutation @join__type(graph: A) { a: Int }
type Product @join__type(graph: A, key: "id") { id: ID! cat: Cat }
type Cat @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  name: String @join__field(graph: A, external: true) @join__field(graph: B)
}
"#;
    let out = run(sdl, "{ products { cat { name } } }");
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(out.ops.len(), 1, "{:?}", out.ops);
    // the same field without the provides path goes to B
    let other = run(
        sdl.replace(r#", provides: "cat { name }""#, "").leak(),
        "{ products { cat { name } } }",
    );
    assert_eq!(other.ops.len(), 2, "{:?}", other.ops);
}

#[test]
fn requires_chain() {
    // C.include needs B.expensive, which needs A.price: three waves, and B's
    // representation carries price
    let sdl = r#"
type Query @join__type(graph: A) { product: Product @join__field(graph: A) }
type Mutation @join__type(graph: A) { a: Int }
type Product @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  price: Float @join__field(graph: A) @join__field(graph: B, external: true)
  expensive: Boolean @join__field(graph: B, requires: "price") @join__field(graph: C, external: true)
  include: Boolean @join__field(graph: C, requires: "expensive")
}
"#;
    let out = run(sdl, "{ product { include } }");
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(out.spots, 0);
    assert_eq!(
        out.ops
            .iter()
            .map(|o| (o.0.as_str(), o.1))
            .collect::<Vec<_>>(),
        [("a", 0), ("b", 1), ("c", 2)]
    );
    assert!(out.ops[0].2.contains("price"), "{}", out.ops[0].2);
}

const BRANCHES: &str = r#"
type Query @join__type(graph: A) { thing: Thing @join__field(graph: A) }
type Mutation @join__type(graph: A) { a: Int }
union Thing @join__type(graph: A) @join__unionMember(graph: A, member: "Left") @join__unionMember(graph: A, member: "Right") = Left | Right
type Left @join__type(graph: A) { x: T }
type Right @join__type(graph: A) { x: T }
type T @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") { id: ID! f(a: Int): Int @join__field(graph: B) g: Int @join__field(graph: B) }
"#;

#[test]
fn a_field_aliased_typename_moves_the_added_one() {
    // the client's `__typename: x` takes the key: the type comes under another one
    let out = run(
        BRANCHES,
        "{ thing { ... on Left { __typename: x { id } } } }",
    );
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(out.spots, 0);
    assert_eq!(
        out.ops[0].2,
        "{thing{...on Left{__typename:x{id}} __typename_811c9dc5:__typename}}"
    );
}

#[test]
fn branches_that_cant_merge_get_their_own_fetch() {
    // `y` means f(a:1) under Left and f(a:2) under Right: one entity selection
    // at `thing.x` can't hold both, so each branch gets its own fetch
    for q in [
        "{ thing { ... on Left { x { y: f(a: 1) } } ... on Right { x { y: f(a: 2) } } } }",
        "{ thing { ...L ...R } } fragment L on Left { x { y: f(a: 1) } } fragment R on Right { x { y: f(a: 2) } }",
    ] {
        let out = run(BRANCHES, q);
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        assert_eq!(out.ops.len(), 2, "{:?}", out.ops);
        assert!(out.ops[1].2.contains("_e0:") && out.ops[1].2.contains("_e1:"), "{}", out.ops[1].2);
        assert!(!out.ops[1].2.contains("y:f(a:1) y:f(a:2)"), "{}", out.ops[1].2);
    }
    // different fields per branch: each branch gets its own, nothing fetched for the other
    let split = run(
        BRANCHES,
        "{ thing { ... on Left { x { f(a: 1) } } ... on Right { x { g } } } }",
    );
    assert_eq!(split.ops.len(), 2);
    let text = &split.ops[1].2;
    assert!(
        text.contains("{...on T{f(a:1)}}") && text.contains("{...on T{g}}"),
        "{text}"
    );
    // the same fields in both: one fetch at the plain path
    let same = run(
        BRANCHES,
        "{ thing { ... on Left { x { g } } ... on Right { x { g } } } }",
    );
    assert_eq!(same.ops.len(), 2);
    assert!(!same.ops[1].2.contains("_e1:"), "{}", same.ops[1].2);
}

const IOBJ: &str = r#"
type Query @join__type(graph: A) @join__type(graph: B) {
  users: [Node] @join__field(graph: A)
  others: [Node] @join__field(graph: B)
}
type Mutation @join__type(graph: A) { a: Int }
interface Node @join__type(graph: A, key: "id") @join__type(graph: B, key: "id", isInterfaceObject: true) {
  id: ID!
  name: String @join__field(graph: A)
  nick: String @join__field(graph: B)
}
type User implements Node @join__implements(graph: A, interface: "Node") @join__type(graph: A, key: "id") {
  id: ID!
  name: String
  age: Int
  nick: String @join__field
}
"#;

#[test]
fn interface_object_fields() {
    // B's objects are fetched as the interface, both ways
    let out = run(IOBJ, "{ users { name nick } others { name nick } }");
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(out.spots, 0);
    let texts: Vec<&str> = out.ops.iter().map(|o| o.2.as_str()).collect();
    assert!(texts.contains(&"query($representations:[_Any!]!){_entities(representations:$representations){...on Node{nick}}}"), "{texts:#?}");
    assert!(texts.contains(&"query($representations:[_Any!]!){_entities(representations:$representations){...on Node{name}}}"), "{texts:#?}");
}

#[test]
fn interface_object_real_type() {
    // B can't tell a User apart: __typename and `... on User` come from A
    let out = run(IOBJ, "{ others { __typename ... on User { age nick } } }");
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(out.spots, 0);
    assert_eq!(out.ops[0].2, "{others{__typename id}}");
    assert!(
        out.ops[1]
            .2
            .contains("...on Node{__typename ...on User{age __typename id}}"),
        "{:?}",
        out.ops
    );
    // User.nick only through the interface object, back in B
    assert_eq!(out.ops[2].2, "query($representations:[_Any!]!){_entities(representations:$representations){...on Node{nick}}}");
}

#[test]
fn defer_fetches_apart() {
    // the deferred fields come by entity fetches of their own (even back into
    // A), in a request apart from the primary; the key field stays put
    let out = run(
        USERS,
        "{ me { ... @defer(label: \"x\") { id name reviews { body } } } }",
    );
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(out.spots, 0);
    assert_eq!(out.ops[0].2, "{me{id __typename}}");
    let texts: Vec<&str> = out.ops.iter().map(|o| o.2.as_str()).collect();
    assert!(texts.contains(&"query($representations:[_Any!]!){_entities(representations:$representations){...on User{name}}}"), "{texts:#?}");
    assert!(texts.contains(&"query($representations:[_Any!]!){_entities(representations:$representations){...on User{reviews{body}}}}"), "{texts:#?}");
    assert!(!texts.iter().any(|t| t.contains("@defer")), "{texts:#?}");
}

#[test]
fn defer_beside_another_directive_is_deferred() {
    // the other directive stays with the router, like @defer
    let out = run(
        USERS,
        "{ me { ... @defer(label: \"x\") @tag { name reviews { body } } } }",
    );
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(out.ops[0].2, "{me{__typename id}}", "{:#?}", out.ops);
    let texts: Vec<&str> = out.ops.iter().map(|o| o.2.as_str()).collect();
    assert!(texts.iter().all(|t| !t.contains("@defer")), "{texts:#?}");
    assert!(texts.iter().all(|t| !t.contains("@tag")), "{texts:#?}");
    // at the root too: a request of its own, not merged with `users`
    let out = run(USERS, "{ users { id } ... @defer @tag { me { name } } }");
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    let texts: Vec<&str> = out.ops.iter().map(|o| o.2.as_str()).collect();
    assert_eq!(texts.len(), 2, "{texts:#?}");
    assert!(texts.contains(&"{users{id}}"), "{texts:#?}");
    assert!(texts.contains(&"{me{name}}"), "{texts:#?}");
}

const CTX: &str = r#"
type Query @join__type(graph: A) { org: Org @join__field(graph: A) }
type Org @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @context(name: "a__org") {
  id: ID!
  currency: String @join__field(graph: B)
  items: [Item] @join__field(graph: A)
}
type Item @join__type(graph: A, key: "id") {
  id: ID!
  price: Int @join__field(graph: A, contextArguments: [{context: "a__org", name: "cur", type: "String", selection: "{ currency }"}])
}
"#;

#[test]
fn from_context() {
    // the context value comes from B at the ancestor first, then the field
    // by an entity fetch carrying it as a variable
    let out = run(CTX, "{ org { items { price } } }");
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(out.spots, 0);
    assert_eq!(out.ops.len(), 3, "{:?}", out.ops);
    assert_eq!(out.ops[1].2, "query($representations:[_Any!]!){_entities(representations:$representations){...on Org{currency}}}");
    assert_eq!(out.ops[2].1, 2);
    assert!(
        out.ops[2].2.contains("price(cur:$__context_0"),
        "{:?}",
        out.ops
    );
}

#[test]
fn from_context_only_at_the_nearest_ancestor() {
    // `org` sets the context too, but `price` reads the nearer `parent`: no keys for `org`
    let sdl = CTX.replace(
        "items: [Item]",
        "parent: Org @join__field(graph: A)\n  items: [Item]",
    );
    let out = run(
        Box::leak(sdl.into_boxed_str()),
        "{ org { parent { items { price } } } }",
    );
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(out.spots, 0);
    assert_eq!(
        out.ops[0].2,
        "{org{parent{items{__typename id} __typename id}}}"
    );
}

#[test]
fn display() {
    let src: &'static str = Box::leak(format!("{HEAD}{USERS}").into_boxed_str());
    let s = schema::load(src).unwrap();
    let o = op::parse(
        "query($n: Int = 3) { users { name reviews { body } } a: me { name } }",
        &s,
    )
    .unwrap();
    let p = plan::plan(&s, &o);
    let reqs = print::requests(&p);
    let text = print::render(&p, &reqs, false);
    assert_eq!(
        text,
        "fetches
  fetch               after
  [0] a               -
  [1] b               [0]

[0] a
  out
    { users { name __typename id } a: me { name } }

[1] b   after [0]
  merge
    users.@
  in
    ... on User { __typename id }
  out
    ... on User { reviews { body } }
"
    );
}

#[test]
fn required_fields_follow_the_condition_of_what_needs_them() {
    // `t4` needs `t3`; with `t4` under @include, `t3` is fetched under it too
    const REQ: &str = r#"
type Query @join__type(graph: A) { t: T @join__field(graph: A) }
type Mutation @join__type(graph: A) { a: Int }
type T @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  t2: String @join__field(graph: B)
  t3: String @join__field(graph: B) @join__field(graph: C, external: true)
  t4: String @join__field(graph: C, requires: "t3")
}
"#;
    let out = run(
        REQ,
        "query($c: Boolean!) { t { t2 ... @include(if: $c) { t4 } } }",
    );
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    let b = &out.ops.iter().find(|o| o.0 == "b").unwrap().2;
    assert!(b.contains("@include(if:$c){t3}"), "{b}");
    assert!(!b.contains("t2 t3") && !b.contains("t3 t2"), "{b}");
}

#[test]
fn an_added_field_typed_differently_by_siblings_gets_an_alias_per_type() {
    // `n` is `Int!` on A and `Int` on B: both added for @requires in one selection set
    // would clash, so each goes under an alias of its own type
    const APART: &str = r#"
type Query @join__type(graph: A) { t: I @join__field(graph: A) }
type Mutation @join__type(graph: A) { a: Int }
interface I @join__type(graph: A) { id: ID! }
type A implements I @join__implements(graph: A, interface: "I") @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  n: Int! @join__field(graph: A) @join__field(graph: B, external: true)
  x: Int @join__field(graph: B, requires: "n")
}
type B implements I @join__implements(graph: A, interface: "I") @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  n: Int @join__field(graph: A) @join__field(graph: B, external: true)
  x: Int @join__field(graph: B, requires: "n")
}
"#;
    let out = run(APART, "{ t { ... on A { x } ... on B { x } } }");
    assert_eq!(out.spots, 0);
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert_eq!(
        out.ops[0].2,
        "{t{...on A{__typename id n_811c9dc5_1:n} ...on B{__typename id n_811c9dc5_2:n} __typename}}"
    );
    // nothing added with that name: planned as usual
    let ok = run(APART, "{ t { id } }");
    assert_eq!(ok.spots, 0);
}

#[test]
fn required_fields_follow_the_fields_own_condition() {
    // `x @include(if: $c)` needs `n` from the parent fetch: `n` and the key only under it
    const REQ: &str = r#"
type Query @join__type(graph: A) { t: T @join__field(graph: A) }
type Mutation @join__type(graph: A) { a: Int }
type T @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  n: Int @join__field(graph: A) @join__field(graph: B, external: true)
  x: Int @join__field(graph: B, requires: "n")
}
"#;
    let out = run(REQ, "query($c: Boolean!) { t { x @include(if: $c) } }");
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    let a = &out.ops.iter().find(|o| o.0 == "a").unwrap().2;
    assert!(
        a.contains("t{__typename ...on T @include(if:$c){__typename id n}}"),
        "{a}"
    );
}

#[test]
fn nested_escapes_keep_the_condition_of_their_fragment() {
    // `n` is fetched in both branches, so `p` and `q` only go under their own condition
    const NESTED: &str = r#"
type Query @join__type(graph: A) { t: T @join__field(graph: A) }
type Mutation @join__type(graph: A) { a: Int }
type T @join__type(graph: A) { n: N @join__field(graph: A) }
type N @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  p: String @join__field(graph: B)
  q: String @join__field(graph: B)
}
"#;
    let out = run(
        NESTED,
        "query($v: Boolean!) { t { ... @include(if: $v) { n { p } } ... @skip(if: $v) { n { q } } } }",
    );
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    let b = &out.ops.iter().find(|o| o.0 == "b").unwrap().2;
    assert!(b.contains("@include(if:$v){p}"), "{b}");
    assert!(b.contains("@skip(if:$v){q}"), "{b}");
}

/// `run`, with the written fields named `masked` left out, as authorization's filter hands
/// them over (see `op::mask_written`)
fn run_masked(sdl: &str, query: &'static str, masked: &[&str]) -> Out {
    let src: &'static str = Box::leak(format!("{HEAD}{sdl}").into_boxed_str());
    let s = schema::load(src).unwrap();
    let mut o = op::parse(query, &s).unwrap();
    o.masked = o
        .fields
        .iter()
        .map(|f| masked.contains(&o.text(f.name_span)))
        .collect();
    let p = plan::plan(&s, &o);
    let reqs = print::requests(&p);
    Out {
        ops: reqs
            .iter()
            .map(|r| {
                (
                    s.sg_names[r.sg as usize].to_string(),
                    r.wave,
                    r.text.clone(),
                )
            })
            .collect(),
        spots: p.spots.len(),
        errors: check::run(&p, &reqs),
        computed: 0,
        reused: 0,
    }
}

#[test]
fn masked_fields_stay_out_of_the_requests() {
    // a masked field: no entity fetch for it
    let out = run_masked(
        USERS,
        "{ users { name reviews { body } } }",
        &["reviews", "body"],
    );
    assert_eq!(out.ops.len(), 1, "{:?}", out.ops);
    assert_eq!(out.ops[0].2, "{users{name}}");
    // nothing left under `me`: no request at all
    let out = run_masked(USERS, "{ me { name } }", &["me", "name"]);
    assert!(out.ops.is_empty(), "{:?}", out.ops);
    // in a fragment spread twice: out at both
    let q = "{ me { ...U } team { lead { ...U } } } fragment U on User { id name }";
    let out = run_masked(USERS, q, &["name"]);
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    assert!(!out.ops[0].2.contains("name"), "{:?}", out.ops);
}

#[test]
fn a_dollar_in_a_string_is_not_a_variable() {
    let sdl = r#"
type Query @join__type(graph: A) {
  me: User @join__field(graph: A)
}
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  name(x: String): String @join__field(graph: A)
  reviews(y: String): [Review] @join__field(graph: B)
}
type Review @join__type(graph: B) { body: String }
"#;
    let out = run(
        sdl,
        r#"query($s: String) { me { name(x: "$s") reviews(y: $s) { body } } }"#,
    );
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    let a = &out.ops.iter().find(|o| o.0 == "a").unwrap().2;
    let b = &out.ops.iter().find(|o| o.0 == "b").unwrap().2;
    assert!(!a.contains("$s:"), "{a}");
    assert!(b.contains("$s:String"), "{b}");
}

#[test]
fn a_client_variable_keeps_its_name_from_the_routers_own() {
    let out = run(
        USERS,
        "query Q($__none_0: Boolean) { me { id ... @defer(if: $__none_0) { reviews { body } } } }",
    );
    assert!(out.errors.is_empty(), "{:?}", out.errors);
    // the router's own conditions are named apart from the client's `$__none_0`
    for (_, _, text) in &out.ops {
        assert!(!text.contains("$__none_0"), "{text}");
    }
    assert!(
        out.ops[0].2.contains("@include(if:$__none_1)"),
        "{:?}",
        out.ops
    );
}

/// The plan and program of `query` on `USERS`, `@defer` on
fn program(query: &'static str) -> (Vec<String>, crate::fast_exec::program::ExecutionProgram) {
    let src: &'static str = Box::leak(format!("{HEAD}{USERS}").into_boxed_str());
    let s = schema::load(src).unwrap();
    let o = op::parse(query, &s).unwrap();
    let p = plan::plan_with(&s, &o, false);
    let reqs = print::requests(&p);
    let errors = check::run(&p, &reqs);
    assert!(errors.is_empty(), "{errors:?}");
    let program = crate::fast_exec::program::build(&s, &p, &reqs);
    (reqs.iter().map(|r| r.text.clone()).collect(), program)
}

#[test]
fn client_representations_variable_keeps_its_name() {
    // the router's representations go by another name, the client's goes along as is
    let (texts, program) = program(
        "query Q($representations: Boolean!) { me { name reviews { body @include(if: $representations) } } }",
    );
    assert_eq!(
        texts[1],
        "query($__batch_reps_0:[_Any!]!,$representations:Boolean!){_entities(representations:$__batch_reps_0){...on User{reviews{body @include(if:$representations)}}}}"
    );
    let crate::fast_exec::program::RequestKind::Entities(aliases) = &program.requests[1].kind
    else {
        panic!("an entity request");
    };
    assert_eq!(&*aliases[0].var_key, b"\"__batch_reps_0\":");
}

#[test]
fn defer_with_a_space_after_the_at_is_deferred() {
    let (_, plain) = program("{ me { id ... @defer { reviews { body } } } }");
    let (_, spaced) = program("{ me { id ... @ defer { reviews { body } } } }");
    assert_eq!(plain.blocks.len(), 1);
    assert_eq!(spaced.blocks.len(), 1);
}

#[test]
fn has_defer_reads_tokens() {
    assert!(print::has_defer("@defer"));
    assert!(print::has_defer("@ defer(label: \"x\")"));
    assert!(print::has_defer("@tag @defer"));
    assert!(!print::has_defer("@deferred"));
    assert!(!print::has_defer("@tag(name: \"@defer\")"));
    assert_eq!(print::no_defer("@ tag @ defer @x"), " @ tag @x");
}

#[test]
fn fragments_spread_twice_per_level_compile_in_linear_time() {
    // each fragment spreads the next twice: 2^24 places if the program walked every spread
    // (the test-only checker does, so it's left out here)
    let mut q = String::from("{me{...F0}}");
    for i in 0..24 {
        q.push_str(&format!(
            " fragment F{i} on User{{...F{n} ...F{n}}}",
            n = i + 1
        ));
    }
    q.push_str(" fragment F24 on User{name}");
    let q: &'static str = Box::leak(q.into_boxed_str());
    let src: &'static str = Box::leak(format!("{HEAD}{USERS}").into_boxed_str());
    let s = schema::load(src).unwrap();
    let o = op::parse(q, &s).unwrap();
    let p = plan::plan_with(&s, &o, false);
    let reqs = print::requests(&p);
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].text, "{me{name}}");
    let start = std::time::Instant::now();
    let program = crate::fast_exec::program::build(&s, &p, &reqs);
    assert!(
        start.elapsed() < std::time::Duration::from_secs(1),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(
        program.layouts.iter().map(|l| l.entries.len()).max(),
        Some(1)
    );
}

#[test]
fn many_aliases_compile_in_linear_time() {
    // every alias is a key of `me` and an entity fetch path: walking a node's keys per key
    // made planning and building quadratic (20k of each took 3 s, release)
    let mut q = String::from("{ me {");
    for i in 0..30_000 {
        q.push_str(&format!(" a{i}: reviews {{ body }} n{i}: name"));
    }
    q.push_str(" } }");
    let q: &'static str = Box::leak(q.into_boxed_str());
    let src: &'static str = Box::leak(format!("{HEAD}{USERS}").into_boxed_str());
    let s = schema::load(src).unwrap();
    let start = std::time::Instant::now();
    let o = op::parse(q, &s).unwrap();
    let p = plan::plan_with(&s, &o, false);
    let reqs = print::requests(&p);
    let program = crate::fast_exec::program::build(&s, &p, &reqs);
    let took = start.elapsed();
    assert!(took < std::time::Duration::from_secs(5), "{took:?}");
    assert!(program.too_large().is_none());
}

const CHAIN: &str = r#"
type Query @join__type(graph: A) { node: Node }
type Mutation @join__type(graph: A) { a: Int }
type Node @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  name: String @join__field(graph: B)
  next: Node @join__field(graph: B)
}
"#;

fn compared(query: &str) -> usize {
    let src = format!("{HEAD}{CHAIN}");
    let s = schema::load(&src).unwrap();
    let o = op::parse(query, &s).unwrap();
    let p = plan::plan(&s, &o);
    assert!(p.spots.is_empty());
    p.stats.compared
}

// `next` is written twice in every fragment: 4^10 pairs of paths to compare for fields that
// can't merge, but only a few pairs of selections
#[test]
fn a_pair_of_selections_is_compared_once() {
    let mut query = "{ node { next { ...F0 } next { other: name ...F0 } } }".to_string();
    for i in 0..10 {
        let next = i + 1;
        query += &format!(
            " fragment F{i} on Node {{ next {{ ...F{next} }} next {{ n{i}: name ...F{next} }} }}"
        );
    }
    query += " fragment F10 on Node { name }";
    let n = compared(&query);
    assert!(n > 0 && n < 1000, "{n}");
}

// two fragments spread by both fragments above them: 2^8 ways to the last ones
#[test]
fn a_fragment_is_compared_once_per_selection() {
    let mut query = "{ node { next { ...F0 } next { other: name ...F0 } } }".to_string();
    for i in 0..8 {
        let next = i + 1;
        for f in ["F", "G"] {
            query += &format!(" fragment {f}{i} on Node {{ {f}{i}: name ...F{next} ...G{next} }}");
        }
    }
    query += " fragment F8 on Node { name } fragment G8 on Node { id }";
    let n = compared(&query);
    assert!(n > 0 && n < 1000, "{n}");
}

// the pair that clashes is reached through type conditions, below selections already compared
#[test]
fn a_clash_between_type_conditions_is_found() {
    let sdl = r#"
type Query @join__type(graph: A) { node: Node }
type Mutation @join__type(graph: A) { a: Int }
type Node @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  pet: Pet @join__field(graph: B)
}
union Pet @join__type(graph: B) @join__unionMember(graph: B, member: "Cat") @join__unionMember(graph: B, member: "Dog") = Cat | Dog
type Cat @join__type(graph: B) { owner: Owner lives: Int }
type Dog @join__type(graph: B) { owner: Owner lives: Int }
type Owner @join__type(graph: B) { name: String email: String }
"#;
    let src = format!("{HEAD}{sdl}");
    let s = schema::load(&src).unwrap();
    let query = "{ node { ...P pet { ...Q ... on Cat { lives } } } }
        fragment P on Node { pet { ...Q } }
        fragment Q on Pet { ... on Cat { owner { x: name } } ... on Dog { owner { x: email } } }";
    let o = op::parse(query, &s).unwrap();
    assert!(plan::plan(&s, &o).stats.second_pass);
}

// two fragments per level, each with an `inner` that spreads the next two: 2^14 ways to the
// deferred field's place, which is looked for in each selection once
#[test]
fn a_deferred_fields_place_is_looked_for_once_per_selection() {
    let sdl = r#"
type Query @join__type(graph: A) { box: Box }
type Mutation @join__type(graph: A) { a: Int }
type Box @join__type(graph: A) { size: Int inner: Box product: Product }
type Product @join__type(graph: A, key: "id") { id: ID! name: String next: Product }
"#;
    let src = format!("{HEAD}{sdl}");
    let s = schema::load(&src).unwrap();
    let mut query = "{ box { ...F0 ...G0 } }".to_string();
    for i in 0..14 {
        let next = i + 1;
        for f in ["F", "G"] {
            query += &format!(
                " fragment {f}{i} on Box {{ inner {{ {f}{i}: size ...F{next} ...G{next} }} }}"
            );
        }
    }
    query += " fragment F14 on Box { product { name ... @defer { next { name } } } }";
    query += " fragment G14 on Box { size }";
    let o = op::parse(&query, &s).unwrap();
    let n = plan::plan(&s, &o).stats.searched;
    assert!(n > 0 && n < 2000, "{n}");
}

// picking owners looks at the clock too: with the time up it stops, it doesn't place all of them
#[test]
fn picking_owners_stops_at_the_deadline() {
    let sdl = r#"
type Query @join__type(graph: A) { node: Node }
type Mutation @join__type(graph: A) { a: Int }
type Node
  @join__type(graph: A, key: "id")
  @join__type(graph: B, key: "id")
  @join__type(graph: C, key: "id") {
  id: ID!
  name: String @join__field(graph: B) @join__field(graph: C)
}
"#;
    let src = format!("{HEAD}{sdl}");
    let s = schema::load(&src).unwrap();
    // fewer fields than the walk takes to look at the clock itself
    let fields: String = (0..500).map(|i| format!(" n{i}: name")).collect();
    let query = format!("{{ node {{{fields} }} }}");
    let o = op::parse(&query, &s).unwrap();
    let units = |deadline| {
        let p = plan::plan_by(&s, &o, false, true, deadline);
        let unit = |n: &&plan::SelectionNode| matches!(n.kind, plan::SelectionKind::Unit(..));
        p.nodes.iter().filter(unit).count()
    };
    assert_eq!(units(None), 500);
    assert!(units(Some(std::time::Instant::now())) < 100);
}

/// (fetches, `Stats::steps`) of `query`, without a deadline and with one that's over
fn with_and_without_time(sdl: &str, query: &str) -> [(usize, usize); 2] {
    let src = format!("{HEAD}{sdl}");
    let s = schema::load(&src).unwrap();
    let o = op::parse(query, &s).unwrap();
    [None, Some(std::time::Instant::now())].map(|deadline| {
        let p = plan::plan_by(&s, &o, false, true, deadline);
        let timed_out = matches!(
            p.spots[..],
            [plan::PlanningIssue {
                kind: plan::IssueKind::TimedOut,
                ..
            }]
        );
        assert_eq!(timed_out, deadline.is_some());
        (p.fetches.len(), p.stats.steps)
    })
}

// two aliases per level: 2^11 places for the last field, from a few dozen fields. Too few for the
// walk to look at the clock
#[test]
fn replaying_a_list_stops_at_the_deadline() {
    let mut query = "{ node { ...F0 } }".to_string();
    for i in 0..11 {
        let next = i + 1;
        query += &format!(
            " fragment F{i} on Node {{ a: next {{ ...F{next} }} b: next {{ ...F{next} }} }}"
        );
    }
    query += " fragment F11 on Node { name }";
    let sdl = CHAIN.replace(
        "next: Node @join__field(graph: B)",
        "next: Node @join__field(graph: A)",
    );
    let [all, timed] = with_and_without_time(&sdl, &query);
    assert!(all.0 > 2000, "{all:?}");
    assert!(timed.0 < 1100, "{timed:?}");
}

// the root field has two owners to choose from: what's below it is looked through for each, once per
// path to it
#[test]
fn choosing_a_root_owner_stops_at_the_deadline() {
    let sdl = r#"
type Query @join__type(graph: A) @join__type(graph: B) { node: Node }
type Mutation @join__type(graph: A) { a: Int }
type Node @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  next: Node @join__field(graph: A) @join__field(graph: B)
  name: String @join__field(graph: C)
}
"#;
    let mut query = "{ node { ...F0 } }".to_string();
    for i in 0..12 {
        let next = i + 1;
        query += &format!(
            " fragment F{i} on Node {{ next {{ ...F{next} }} next {{ x{i}: id ...F{next} }} }}"
        );
    }
    query += " fragment F12 on Node { name }";
    let [all, timed] = with_and_without_time(sdl, &query);
    assert!(all.1 > 8000, "{all:?}");
    assert!(timed.1 < 1100, "{timed:?}");
}
