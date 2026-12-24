//! Odd shapes, answered by hand: no subgraph server.

use bytes::Bytes;
use hive_router::executor::execution::plan::{OperationRun, PreparedRequest};
use hive_router::query_planner::planner::{op, plan, print, schema};

const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
}
type Query @join__type(graph: A) { thing: Thing @join__field(graph: A) }
union Thing @join__type(graph: A) @join__unionMember(graph: A, member: "Left") @join__unionMember(graph: A, member: "Right") = Left | Right
type Left @join__type(graph: A) { v: Int }
type Right @join__type(graph: A) { v: Int }
"#;

/// The client response when the one subgraph answers `body`
fn run(query: String, variables: &[u8], body: &str) -> String {
    run_on(SDL, query, variables, body)
}

fn run_on(sdl: &'static str, query: String, variables: &[u8], body: &str) -> String {
    let s = schema::load(sdl).unwrap();
    let query: &'static str = Box::leak(query.into_boxed_str());
    let o = op::parse(query, &s).unwrap();
    let p = plan::plan(&s, &o);
    let reqs = print::requests(&p);
    let program = hive_router::executor::program::build(&s, &p, &reqs);
    let mut run = OperationRun::new(&program, &s, variables);
    let mut out = Vec::new();
    while !run.is_done() {
        out.clear();
        run.prepare_ready_requests(&mut out);
        for PreparedRequest {
            ticket: request, ..
        } in out.drain(..)
        {
            run.complete(request, Bytes::from(body.to_string()));
        }
    }
    String::from_utf8(run.finish().0).unwrap()
}

#[test]
fn a_type_condition_at_more_than_64_places_still_holds() {
    let q = format!("{{ {} }}", "thing { ... on Left { v } } ".repeat(65));
    let right = run(
        q.clone(),
        b"{}",
        r#"{"data":{"thing":{"__typename":"Right"}}}"#,
    );
    assert_eq!(right, r#"{"data":{"thing":{}}}"#);
    let left = run(
        q,
        b"{}",
        r#"{"data":{"thing":{"__typename":"Left","v":1}}}"#,
    );
    assert_eq!(left, r#"{"data":{"thing":{"v":1}}}"#);
}

#[test]
fn a_key_at_63_64_65_and_128_places_is_written_by_its_type() {
    // one word of places up to 64, more after: both ways at the edges
    for n in [63, 64, 65, 128] {
        let q = format!(
            "{{ {}thing {{ ... on Right {{ v }} }} }}",
            "thing { ... on Left { v } } ".repeat(n - 1)
        );
        for t in ["Left", "Right"] {
            let body = format!(r#"{{"data":{{"thing":{{"__typename":"{t}","v":1}}}}}}"#);
            let out = run(q.clone(), b"{}", &body);
            assert_eq!(out, r#"{"data":{"thing":{"v":1}}}"#, "{n} places, {t}");
        }
        let q = format!("{{ {} }}", "thing { ... on Left { v } } ".repeat(n));
        let body = r#"{"data":{"thing":{"__typename":"Right","v":1}}}"#;
        let out = run(q, b"{}", body);
        assert_eq!(out, r#"{"data":{"thing":{}}}"#, "{n} places, Right");
    }
}

#[test]
fn a_conditional_key_at_63_64_65_and_128_places_is_written_once() {
    // places of one type that may not hold, one every type gets, then one more of that type
    // (after a place that always holds: nothing to write): one word of places up to 64, more
    // after
    for n in [63, 64, 65, 128] {
        let q = format!(
            "query($c: Boolean!) {{ {}thing {{ w: v v }} thing {{ ... on Left {{ v }} }} }}",
            "thing { ... on Left { v @include(if: $c) } } ".repeat(n - 2)
        );
        for t in ["Left", "Right"] {
            for c in ["true", "false"] {
                let body = format!(r#"{{"data":{{"thing":{{"__typename":"{t}","v":1,"w":2}}}}}}"#);
                let vars = format!(r#"{{"c":{c}}}"#);
                let out = run(q.clone(), vars.as_bytes(), &body);
                let want = if t == "Left" && c == "true" {
                    r#"{"data":{"thing":{"v":1,"w":2}}}"#
                } else {
                    r#"{"data":{"thing":{"w":2,"v":1}}}"#
                };
                assert_eq!(out, want, "{n} places, {t}, c: {c}");
            }
        }
    }
}

#[test]
fn more_than_64_repeated_conditional_keys_are_all_written() {
    // every key twice, the first time maybe off: each one is a repeated conditional key
    let fields: String = (0..70)
        .map(|i| format!("k{i}: v @include(if: $c) k{i}: v "))
        .collect();
    let q = format!("query($c: Boolean!) {{ thing {{ ... on Left {{ {fields} }} }} }}");
    let keys: String = (0..70).map(|i| format!(",\"k{i}\":1")).collect();
    let body = format!("{{\"data\":{{\"thing\":{{\"__typename\":\"Left\"{keys}}}}}}}");
    let out = run(q, br#"{"c":true}"#, &body);
    for i in 0..70 {
        assert!(out.contains(&format!("\"k{i}\":1")), "k{i} missing: {out}");
    }
}

#[test]
fn an_interface_nothing_implements_doesnt_panic() {
    const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
}
type Query @join__type(graph: A) { thing: Thing @join__field(graph: A) }
interface Thing @join__type(graph: A) { id: ID }
"#;
    let out = run_on(
        SDL,
        "{ thing { id } }".into(),
        b"{}",
        r#"{"data":{"thing":{"__typename":"Gone","id":"1"}}}"#,
    );
    assert_eq!(out, r#"{"data":{"thing":null}}"#);
}

#[test]
fn compact_and_spaced_strings_have_the_same_projection() {
    let sdl = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { s: String @join__field(graph: A) }
"#;
    for len in [1, 5, 12, 13, 14, 21, 22, 40] {
        let alias = "x".repeat(len);
        let query = format!("query($show:Boolean!) {{ {alias}:s other:s @include(if:$show) }}");
        for value in [r#""a""#, r#""a\"b""#, r#""élève""#, "null"] {
            let expected = format!(r#"{{"data":{{"{alias}":{value}}}}}"#);
            for gap in ["", " \n "] {
                let body =
                    format!(r#"{{"data":{{"{alias}":{gap}{value},"other":"not selected"}}}}"#);
                assert_eq!(
                    run_on(sdl, query.clone(), br#"{"show":false}"#, &body),
                    expected
                );
            }
        }
    }
}

#[test]
fn repeated_nested_objects_keep_late_differences() {
    let sdl = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { groups: [Group] @join__field(graph: A) }
type Group @join__type(graph: A) { label: String rows: [[Row]] }
type Row @join__type(graph: A) { n: Int }
"#;
    let label = "word ".repeat(60);
    let groups = [1, 1, 1, 2, 1, 1, 2, 2, 1, 1]
        .map(|n| format!(r#"{{"label":"{label}","rows":[[],null,[{{"n":{n}}},null]]}}"#))
        .join(",");
    let body = format!(r#"{{"data":{{"groups":[{groups}]}}}}"#);
    let query = "{ groups { label rows { n } } }";
    // The same objects go through the ordinary and cached parsers.
    for size in [4095, 4096] {
        let padded = format!("{body:<size$}");
        assert_eq!(run_on(sdl, query.into(), b"{}", &padded), body);
    }
    let invalid = format!("{body:<4096}").replacen(r#""n":2"#, r#""n":2e"#, 1);
    // The driver turns invalid completions into GraphQL errors. This test
    // invokes the execution engine directly, so check the completion itself.
    let s = schema::load(sdl).unwrap();
    let o = op::parse(query, &s).unwrap();
    let p = plan::plan(&s, &o);
    let program = hive_router::executor::program::build(&s, &p, &print::requests(&p));
    let mut run = OperationRun::new(&program, &s, b"{}");
    let mut requests = Vec::new();
    run.prepare_ready_requests(&mut requests);
    assert!(matches!(
        run.complete(requests.pop().unwrap().ticket, Bytes::from(invalid)),
        hive_router::executor::execution::plan::Completion::Invalid
    ));
}

#[test]
fn repeated_entities_retain_every_target() {
    let sdl = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { rows: [Row] @join__field(graph: A) }
type Row @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  label: String
  score: Int @join__field(graph: B)
}
"#;
    let label = "abc".repeat(90);
    let rows = (0..32)
        .map(|i| {
            format!(
                r#"{{"id":"{}","__typename":"Row","label":"{label}"}}"#,
                i % 2
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let (sent, out) = run_sent(
        sdl,
        "{ rows { id label score } }",
        &format!(r#"{{"data":{{"rows":[{rows}]}}}}"#),
        r#"{"data":{"_entities":[{"score":10},{"score":11}]}}"#,
    );
    assert_eq!(sent.len(), 2);
    let data: serde_json::Value = serde_json::from_str(&out).unwrap();
    let rows = data["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 32);
    for (i, row) in rows.iter().enumerate() {
        assert_eq!(row["score"], 10 + i % 2);
    }
}

#[test]
fn nested_entity_paths_keep_order_and_skip_nulls_between_runs() {
    let sdl = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { groups: [Group] @join__field(graph: A) }
type Group @join__type(graph: A) { rows: [[T]] }
type T @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  n: Int @join__field(graph: B)
}
"#;
    let query = "{ groups { rows { n } } }";
    let (_, out) = run_sent(
        sdl,
        query,
        r#"{"data":{"groups":[{"rows":[[{"__typename":"T","id":"2"},null],[]]},null,{"rows":[[{"__typename":"T","id":"1"},{"__typename":"T","id":"2"}]]}]}}"#,
        r#"{"data":{"_entities":[{"n":2},{"n":1}]}}"#,
    );
    assert_eq!(
        out,
        r#"{"data":{"groups":[{"rows":[[{"n":2},null],[]]},null,{"rows":[[{"n":1},{"n":2}]]}]}}"#
    );
    let (sent, out) = run_sent(
        sdl,
        query,
        r#"{"data":{"groups":[{"rows":[null,[]]}]}}"#,
        r#"{"data":{"_entities":[]}}"#,
    );
    assert_eq!(sent.len(), 1);
    assert_eq!(out, r#"{"data":{"groups":[{"rows":[null,[]]}]}}"#);
}

#[test]
fn a_requires_under_a_key_field_is_sent_too() {
    // key `list { id }` and @requires `list { extra }`: both go under the one `list`
    const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) @join__type(graph: B) { t: T @join__field(graph: A) }
type T @join__type(graph: A, key: "list { id }") @join__type(graph: B, key: "list { id }") {
  list: [Item!]!
  x: String @join__field(graph: B, requires: "list { extra }")
}
type Item @join__type(graph: A) @join__type(graph: B) {
  id: ID!
  extra: String @join__field(graph: A) @join__field(graph: B, external: true)
}
"#;
    let (sent, out) = run_sent(
        SDL,
        "{ t { x } }",
        r#"{"data":{"t":{"__typename":"T","list":[{"id":"1","extra":"e"}]}}}"#,
        r#"{"data":{"_entities":[{"x":"ok"}]}}"#,
    );
    let entities = sent.iter().find(|b| b.contains("_entities")).unwrap();
    assert!(entities.contains(r#""extra":"e""#), "{entities}");
    assert_eq!(out, r#"{"data":{"t":{"x":"ok"}}}"#);
}

/// Runs `query`, answering entity calls with `entities` and the rest with `root`. The
/// request bodies and the client response.
fn run_sent(
    sdl: &'static str,
    query: &'static str,
    root: &str,
    entities: &str,
) -> (Vec<String>, String) {
    run_sent_with(sdl, query, b"{}", root, entities)
}

fn run_sent_with(
    sdl: &'static str,
    query: &'static str,
    vars: &[u8],
    root: &str,
    entities: &str,
) -> (Vec<String>, String) {
    let s = schema::load(sdl).unwrap();
    let o = op::parse(query, &s).unwrap();
    let p = plan::plan(&s, &o);
    let reqs = print::requests(&p);
    let program = hive_router::executor::program::build(&s, &p, &reqs);
    let mut run = OperationRun::new(&program, &s, vars);
    let (mut out, mut sent) = (Vec::new(), Vec::new());
    while !run.is_done() {
        out.clear();
        run.prepare_ready_requests(&mut out);
        for PreparedRequest {
            ticket: request,
            body,
        } in out.drain(..)
        {
            let body = String::from_utf8(body).unwrap();
            let answer = if body.contains("_entities") {
                entities
            } else {
                root
            };
            sent.push(body);
            run.complete(request, Bytes::from(answer.to_string()));
        }
    }
    (sent, String::from_utf8(run.finish().0).unwrap())
}

#[test]
fn a_requires_with_nested_type_conditions_is_sent_whole() {
    // `... on Node { ... on Leaf { deep } }`: `deep` goes in for a Leaf
    const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { t: T @join__field(graph: A) }
type T @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  item: Node @join__field(graph: A) @join__field(graph: B, external: true)
  x: String @join__field(graph: B, requires: "item { ... on Node { name ... on Leaf { deep } } }")
}
interface Node @join__type(graph: A) @join__type(graph: B) { name: String }
type Leaf implements Node @join__implements(graph: A, interface: "Node") @join__implements(graph: B, interface: "Node") @join__type(graph: A) @join__type(graph: B) {
  name: String @join__field(graph: A) @join__field(graph: B, external: true)
  deep: String @join__field(graph: A) @join__field(graph: B, external: true)
}
type Other implements Node @join__implements(graph: A, interface: "Node") @join__implements(graph: B, interface: "Node") @join__type(graph: A) @join__type(graph: B) {
  name: String @join__field(graph: A) @join__field(graph: B, external: true)
}
"#;
    let (sent, out) = run_sent(
        SDL,
        "{ t { x } }",
        r#"{"data":{"t":{"__typename":"T","id":"1","item":{"__typename":"Leaf","name":"n","deep":"d"}}}}"#,
        r#"{"data":{"_entities":[{"x":"ok"}]}}"#,
    );
    let entities = sent.iter().find(|b| b.contains("_entities")).unwrap();
    assert!(entities.contains(r#""deep":"d""#), "{entities}");
    assert_eq!(out, r#"{"data":{"t":{"x":"ok"}}}"#);
}

#[test]
fn entities_of_a_type_whose_part_is_switched_off_arent_sent() {
    // `... on A @include(if: $v) { x }` with `$v` false: only the B goes to `_entities`
    const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { all: [I] @join__field(graph: A) }
interface I @join__type(graph: A) { id: ID! }
type A implements I @join__implements(graph: A, interface: "I") @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  x: String @join__field(graph: B)
}
type B implements I @join__implements(graph: A, interface: "I") @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  y: String @join__field(graph: B)
}
"#;
    let (sent, out) = run_sent_with(
        SDL,
        "query($v: Boolean!) { all { ... on A @include(if: $v) { x } ... on B { y } } }",
        br#"{"v":false}"#,
        r#"{"data":{"all":[{"__typename":"A","id":"1"},{"__typename":"B","id":"2"}]}}"#,
        r#"{"data":{"_entities":[{"y":"b"}]}}"#,
    );
    let entities = sent.iter().find(|b| b.contains("_entities")).unwrap();
    assert!(!entities.contains(r#""id":"1""#), "{entities}");
    assert!(entities.contains(r#""id":"2""#), "{entities}");
    assert_eq!(out, r#"{"data":{"all":[{},{"y":"b"}]}}"#);
}

#[test]
fn from_context_values_go_in_one_request_a_copy_per_value() {
    // `price` reads `currency` of the `P` above it: the items of each P go with its value
    const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { ps: [P] @join__field(graph: A) }
type P @join__type(graph: A, key: "id") @context(name: "c") {
  id: ID!
  currency: String @join__field(graph: A)
  items: [I] @join__field(graph: A)
}
type I @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  price: String @join__field(graph: B, contextArguments: [{context: "c", name: "cur", type: "String", selection: "{ currency }"}])
}
"#;
    let s = schema::load(SDL).unwrap();
    let o = op::parse("{ ps { items { price } } }", &s).unwrap();
    let p = plan::plan(&s, &o);
    assert!(
        p.spots.is_empty(),
        "{:?}",
        p.spots.iter().map(|x| x.kind).collect::<Vec<_>>()
    );
    let reqs = print::requests(&p);
    let program = hive_router::executor::program::build(&s, &p, &reqs);
    let mut run = OperationRun::new(&program, &s, b"{}");
    let (mut out, mut sent) = (Vec::new(), Vec::new());
    while !run.is_done() {
        out.clear();
        run.prepare_ready_requests(&mut out);
        for PreparedRequest {
            ticket: request,
            body,
        } in out.drain(..)
        {
            let body = String::from_utf8(body).unwrap();
            let answer = match () {
                _ if !body.contains("_entities") => {
                    r#"{"data":{"ps":[{"id":"1","currency":"EUR","items":[{"__typename":"I","id":"a"},{"__typename":"I","id":"b"}]},{"id":"2","currency":"USD","items":[{"__typename":"I","id":"c"}]}]}}"#
                }
                _ => {
                    r#"{"data":{"_entities_0":[{"price":"1 EUR"},{"price":"2 EUR"}],"_entities_1":[{"price":"3 USD"}]}}"#
                }
            };
            sent.push(body);
            run.complete(request, Bytes::from(answer));
        }
    }
    let entities: Vec<&String> = sent.iter().filter(|b| b.contains("_entities")).collect();
    assert_eq!(entities.len(), 1, "{entities:?}");
    let body = entities[0];
    assert!(
        body.contains("_entities_1:_entities(representations:$representations_1)"),
        "{body}"
    );
    assert!(body.contains(r#""__context_0_0":"EUR","representations_0":[{"__typename":"I","id":"a"},{"__typename":"I","id":"b"}]"#), "{body}");
    assert!(
        body.contains(r#""__context_0_1":"USD","representations_1":[{"__typename":"I","id":"c"}]"#),
        "{body}"
    );
    let out = String::from_utf8(run.finish().0).unwrap();
    assert_eq!(
        out,
        r#"{"data":{"ps":[{"items":[{"price":"1 EUR"},{"price":"2 EUR"}]},{"items":[{"price":"3 USD"}]}]}}"#
    );
}

#[test]
fn interface_object_gets_the_interface_as_typename() {
    // B has `Node` as an interface object: it can't resolve a `User`, only a `Node`
    const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) @join__type(graph: B) { users: [Node] @join__field(graph: A) }
interface Node @join__type(graph: A, key: "id") @join__type(graph: B, key: "id", isInterfaceObject: true) {
  id: ID!
  nick: String @join__field(graph: B)
}
type User implements Node @join__implements(graph: A, interface: "Node") @join__type(graph: A, key: "id") {
  id: ID!
  nick: String @join__field
}
"#;
    let s = schema::load(SDL).unwrap();
    let o = op::parse("{ users { nick } }", &s).unwrap();
    let p = plan::plan(&s, &o);
    assert!(p.spots.is_empty());
    let reqs = print::requests(&p);
    let program = hive_router::executor::program::build(&s, &p, &reqs);
    let mut run = OperationRun::new(&program, &s, b"{}");
    let (mut out, mut sent) = (Vec::new(), Vec::new());
    while !run.is_done() {
        out.clear();
        run.prepare_ready_requests(&mut out);
        for PreparedRequest {
            ticket: request,
            body,
        } in out.drain(..)
        {
            let body = String::from_utf8(body).unwrap();
            let answer = if body.contains("_entities") {
                r#"{"data":{"_entities":[{"nick":"n1"}]}}"#
            } else {
                r#"{"data":{"users":[{"__typename":"User","id":"1"}]}}"#
            };
            sent.push(body);
            run.complete(request, Bytes::from(answer));
        }
    }
    let entities = sent.iter().find(|b| b.contains("_entities")).unwrap();
    assert!(
        entities.contains(r#"[{"__typename":"Node","id":"1"}]"#),
        "{entities}"
    );
    let out = String::from_utf8(run.finish().0).unwrap();
    assert_eq!(out, r#"{"data":{"users":[{"nick":"n1"}]}}"#);
}

#[test]
fn field_aliased_per_type_goes_back_under_its_name() {
    // `n` is `Int!` on A and `Int` on B: fetched as an alias per type, sent as `n`
    const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { t: [I] @join__field(graph: A) }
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
    let s = schema::load(SDL).unwrap();
    let o = op::parse("{ t { ... on A { x } ... on B { x } } }", &s).unwrap();
    let p = plan::plan(&s, &o);
    assert!(p.spots.is_empty());
    let reqs = print::requests(&p);
    let program = hive_router::executor::program::build(&s, &p, &reqs);
    let mut run = OperationRun::new(&program, &s, b"{}");
    let (mut out, mut sent) = (Vec::new(), Vec::new());
    while !run.is_done() {
        out.clear();
        run.prepare_ready_requests(&mut out);
        for PreparedRequest {
            ticket: request,
            body,
        } in out.drain(..)
        {
            let body = String::from_utf8(body).unwrap();
            let answer = if body.contains("_entities") {
                r#"{"data":{"_entities":[{"x":10},{"x":20}]}}"#
            } else {
                r#"{"data":{"t":[{"__typename":"A","id":"1","n_811c9dc5_1":1},{"__typename":"B","id":"2","n_811c9dc5_2":2}]}}"#
            };
            sent.push(body);
            run.complete(request, Bytes::from(answer));
        }
    }
    let entities = sent.iter().find(|b| b.contains("_entities")).unwrap();
    assert!(
        entities.contains(r#"{"__typename":"A","id":"1","n":1}"#),
        "{entities}"
    );
    assert!(
        entities.contains(r#"{"__typename":"B","id":"2","n":2}"#),
        "{entities}"
    );
    let out = String::from_utf8(run.finish().0).unwrap();
    assert_eq!(out, r#"{"data":{"t":[{"x":10},{"x":20}]}}"#);
}

#[test]
fn an_entity_is_sent_only_for_the_parts_that_ask_about_its_type() {
    // `eur` lives on the interface object, so the `... on Cat` narrowing can't go into the
    // `pricing` query: the representations have to leave Dogs out when only that part is on
    const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  PRICING @join__graph(name: "pricing", url: "")
  SHOP @join__graph(name: "shop", url: "")
}
interface Node
  @join__type(graph: PRICING, key: "id", isInterfaceObject: true)
  @join__type(graph: SHOP, key: "id")
{
  id: ID!
  eur: Int! @join__field(graph: PRICING)
}
type Cat implements Node @join__implements(graph: SHOP, interface: "Node") @join__type(graph: SHOP, key: "id") {
  id: ID!
  eur: Int! @join__field
}
type Dog implements Node @join__implements(graph: SHOP, interface: "Node") @join__type(graph: SHOP, key: "id") {
  id: ID!
  eur: Int! @join__field
}
type Query @join__type(graph: PRICING) @join__type(graph: SHOP) {
  things: [Node!]! @join__field(graph: SHOP)
}
"#;
    let s = schema::load(SDL).unwrap();
    let query = "query($x: Boolean!, $y: Boolean!) { things { id \
        ... on Node @include(if: $x) { eur } \
        ... on Node @include(if: $y) { ... on Cat { eur } } } }";
    let o = op::parse(query, &s).unwrap();
    let p = plan::plan(&s, &o);
    let reqs = print::requests(&p);
    let program = hive_router::executor::program::build(&s, &p, &reqs);
    let sent = |variables: &[u8]| {
        let mut run = OperationRun::new(&program, &s, variables);
        let (mut out, mut sent) = (Vec::new(), String::new());
        while !run.is_done() {
            out.clear();
            run.prepare_ready_requests(&mut out);
            for PreparedRequest {
                ticket: request,
                body,
            } in out.drain(..)
            {
                let body = String::from_utf8(body).unwrap();
                let answer = if body.contains("_entities") {
                    sent = body;
                    r#"{"data":{"_entities":[{"eur":1},{"eur":2}]}}"#
                } else {
                    r#"{"data":{"things":[{"__typename":"Cat","id":"c1"},{"__typename":"Dog","id":"d1"}]}}"#
                };
                run.complete(request, Bytes::from(answer));
            }
        }
        sent
    };
    let both = sent(br#"{"x":true,"y":true}"#);
    assert!(
        both.contains(r#""id":"c1""#) && both.contains(r#""id":"d1""#),
        "{both}"
    );
    let cats = sent(br#"{"x":false,"y":true}"#);
    assert!(cats.contains(r#""id":"c1""#), "{cats}");
    assert!(!cats.contains(r#""id":"d1""#), "{cats}");
    assert_eq!(sent(br#"{"x":false,"y":false}"#), "");
}

#[test]
fn an_inaccessible_enum_value_is_nulled() {
    const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
}
type Query @join__type(graph: A) { color: Color @join__field(graph: A) }
enum Color @join__type(graph: A) {
  RED @join__enumValue(graph: A)
  SECRET @inaccessible @join__enumValue(graph: A)
}
"#;
    let ok = run_on(
        SDL,
        "{ color }".into(),
        b"{}",
        r#"{"data":{"color":"RED"}}"#,
    );
    assert_eq!(ok, r#"{"data":{"color":"RED"}}"#);
    let hidden = run_on(
        SDL,
        "{ color }".into(),
        b"{}",
        r#"{"data":{"color":"SECRET"}}"#,
    );
    assert!(hidden.contains(r#""color":null"#), "{hidden}");
    assert!(hidden.contains("not a valid enum value"), "{hidden}");
}

#[test]
fn an_interface_object_nothing_implements_keeps_its_fields() {
    // `Node` has no object types; `b` answers for it as an interface object
    const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) @join__type(graph: B) { b: Node @join__field(graph: B) }
interface Node @join__type(graph: A, key: "id") @join__type(graph: B, key: "id", resolvable: false, isInterfaceObject: true) {
  id: ID!
  field: String @join__field(graph: B)
}
"#;
    let out = run_on(
        SDL,
        "{ b { id field } }".into(),
        b"{}",
        r#"{"data":{"b":{"__typename":"Node","id":"n1","field":"foo"}}}"#,
    );
    assert_eq!(out, r#"{"data":{"b":{"id":"n1","field":"foo"}}}"#);
}

#[test]
fn a_root_field_on_an_interface_object_keeps_its_items() {
    // B has `Node` as an interface object and answers with the interface as typename
    const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) @join__type(graph: B) { nodes: [Node] @join__field(graph: B) }
interface Node @join__type(graph: A, key: "id") @join__type(graph: B, key: "id", isInterfaceObject: true) {
  id: ID!
  nick: String! @join__field(graph: B)
}
type Bot implements Node @join__implements(graph: A, interface: "Node") @join__type(graph: A, key: "id") {
  id: ID!
  nick: String @join__field
}
type User implements Node @join__implements(graph: A, interface: "Node") @join__type(graph: A, key: "id") {
  id: ID!
  nick: String @join__field
}
"#;
    let s = schema::load(SDL).unwrap();
    let o = op::parse("{ nodes { nick } }", &s).unwrap();
    let p = plan::plan(&s, &o);
    let reqs = print::requests(&p);
    let program = hive_router::executor::program::build(&s, &p, &reqs);
    let mut run = OperationRun::new(&program, &s, b"{}");
    let (mut out, mut sent) = (Vec::new(), Vec::new());
    while !run.is_done() {
        out.clear();
        run.prepare_ready_requests(&mut out);
        for PreparedRequest {
            ticket: request,
            body,
        } in out.drain(..)
        {
            sent.push(String::from_utf8(body).unwrap());
            let answer = r#"{"data":{"nodes":[{"__typename":"Node","id":"1","nick":"n1"}]}}"#;
            run.complete(request, Bytes::from(answer));
        }
    }
    let out = String::from_utf8(run.finish().0).unwrap();
    assert_eq!(out, r#"{"data":{"nodes":[{"nick":"n1"}]}}"#, "{sent:?}");
}

#[test]
fn a_field_the_subgraph_types_differently_comes_back_under_its_key() {
    // `v` is `Int` here but `Int!` in A's subgraph: fetched as `v__A: v` and renamed back
    const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
}
type Query @join__type(graph: A) { t: [I] @join__field(graph: A) }
interface I @join__type(graph: A) { v: Int }
type A implements I @join__implements(graph: A, interface: "I") @join__type(graph: A) {
  v: Int @join__field(graph: A, type: "Int!")
  o: O @join__field(graph: A, type: "O!")
}
type B implements I @join__implements(graph: A, interface: "I") @join__type(graph: A) {
  v: Int
  o: O
}
type O @join__type(graph: A) { x: Int y: Int }
"#;
    let q =
        "{ t { ... on A { v o { x } } ... on B { v o { x } } } t2: t { ... on A { o { y } } } }";
    let s = schema::load(SDL).unwrap();
    let o = op::parse(q, &s).unwrap();
    let p = plan::plan(&s, &o);
    assert!(!p.renames.is_empty(), "nothing renamed");
    let reqs = print::requests(&p);
    let program = hive_router::executor::program::build(&s, &p, &reqs);
    let mut run = OperationRun::new(&program, &s, b"{}");
    let (mut out, mut sent) = (Vec::new(), Vec::new());
    while !run.is_done() {
        out.clear();
        run.prepare_ready_requests(&mut out);
        for PreparedRequest {
            ticket: request,
            body,
        } in out.drain(..)
        {
            sent.push(String::from_utf8(body).unwrap());
            let answer = r#"{"data":{"t":[{"__typename":"A","v__A":1,"o__A":{"x":2}},{"__typename":"B","v":3,"o":{"x":4}}],"t2":[{"__typename":"A","o__A":{"y":5}}]}}"#;
            run.complete(request, Bytes::from(answer));
        }
    }
    assert!(sent[0].contains("v__A:v"), "{sent:?}");
    let out = String::from_utf8(run.finish().0).unwrap();
    assert_eq!(
        out, r#"{"data":{"t":[{"v":1,"o":{"x":2}},{"v":3,"o":{"x":4}}],"t2":[{"o":{"y":5}}]}}"#,
        "{sent:?}"
    );
}

#[test]
fn an_object_of_an_inaccessible_type_is_nulled() {
    const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
}
type Query @join__type(graph: A) { t: [I] @join__field(graph: A) }
interface I @join__type(graph: A) { v: Int }
type Shown implements I @join__implements(graph: A, interface: "I") @join__type(graph: A) { v: Int }
type Hidden implements I @join__implements(graph: A, interface: "I") @join__type(graph: A) @inaccessible { v: Int }
"#;
    let out = run_on(
        SDL,
        "{ t { __typename v } }".into(),
        b"{}",
        r#"{"data":{"t":[{"__typename":"Shown","v":1},{"__typename":"Hidden","v":2}]}}"#,
    );
    assert_eq!(out, r#"{"data":{"t":[{"__typename":"Shown","v":1},null]}}"#);
}

#[test]
fn same_name_leaves_of_different_types_are_aliased_apart() {
    // `meta` is JSON on Left and String on Right: one selection set can't have both as
    // `meta`, so Right's goes out as `meta__Right` and comes back as `meta`
    const SDL: &str = r#"
schema { query: Query }
scalar JSON @join__type(graph: A)
enum join__Graph {
  A @join__graph(name: "a", url: "")
}
type Query @join__type(graph: A) { things: [Thing] @join__field(graph: A) }
union Thing @join__type(graph: A) @join__unionMember(graph: A, member: "Left") @join__unionMember(graph: A, member: "Right") = Left | Right
type Left @join__type(graph: A) { meta: JSON }
type Right @join__type(graph: A) { meta: String }
"#;
    let (sent, out) = run_sent(
        SDL,
        "{ things { ... on Left { meta } ... on Right { meta } } }",
        r#"{"data":{"things":[{"__typename":"Left","meta":{"a":1}},{"__typename":"Right","meta__Right":"b"}]}}"#,
        "",
    );
    assert!(sent[0].contains("...on Left{meta}"), "{sent:?}");
    assert!(sent[0].contains("meta__Right:meta"), "{sent:?}");
    assert_eq!(
        out,
        r#"{"data":{"things":[{"meta":{"a":1}},{"meta":"b"}]}}"#
    );
}

#[test]
fn an_object_without_typename_gets_its_declared_type() {
    // no `__typename` where the router asked for one: the fields every member has are still
    // written, a non-null one isn't nulled away
    const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
}
type Query @join__type(graph: A) { things: [Thing!] @join__field(graph: A) }
interface Thing @join__type(graph: A) { id: ID! }
type Left implements Thing @join__type(graph: A) @join__implements(graph: A, interface: "Thing") { id: ID! v: Int }
type Right implements Thing @join__type(graph: A) @join__implements(graph: A, interface: "Thing") { id: ID! }
"#;
    let out = run_on(
        SDL,
        "{ things { id ... on Left { v } } }".into(),
        b"{}",
        r#"{"data":{"things":[{"id":"1","v":2}]}}"#,
    );
    assert_eq!(out, r#"{"data":{"things":[{"id":"1"}]}}"#);
}

#[test]
fn from_context_alias_with_fewer_values_still_sends_its_variable() {
    // `ps` has two currencies, `qs` one: the second copy has no `qs` items, but its variable is
    // a `String!` all the same. Both fetches go in one request
    const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { ps: [P] @join__field(graph: A) qs: [Q] @join__field(graph: A) }
type P @join__type(graph: A, key: "id") @context(name: "c") {
  id: ID!
  currency: String! @join__field(graph: A)
  items: [I] @join__field(graph: A)
}
type Q @join__type(graph: A, key: "id") @context(name: "c") {
  id: ID!
  currency: String! @join__field(graph: A)
  items: [I] @join__field(graph: A)
}
type I @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  price: String @join__field(graph: B, contextArguments: [{context: "c", name: "cur", type: "String!", selection: "{ currency }"}])
}
"#;
    let (sent, _) = run_sent(
        SDL,
        "{ ps { items { price } } qs { items { price } } }",
        r#"{"data":{"ps":[{"id":"1","currency":"EUR","items":[{"__typename":"I","id":"a"}]},{"id":"2","currency":"USD","items":[{"__typename":"I","id":"b"}]}],"qs":[{"id":"3","currency":"PLN","items":[{"__typename":"I","id":"c"}]}]}}"#,
        r#"{"data":{}}"#,
    );
    let entities: Vec<&String> = sent.iter().filter(|b| b.contains("_entities")).collect();
    assert_eq!(entities.len(), 2, "{entities:#?}");
    for body in &entities {
        // each alias reads its own variable, not one fragment's for both
        assert!(body.contains("price(cur:$__context_0)"), "{body}");
        assert!(body.contains("price(cur:$__context_1)"), "{body}");
        assert!(!body.contains(":null"), "{body}");
    }
    assert!(
        entities[1].contains(r#""__context_1":"PLN","__batch_reps_0":[]"#),
        "{}",
        entities[1]
    );
}

#[test]
fn an_entity_whose_key_is_null_is_sent_with_the_null() {
    // `sku` is a nullable key: a null one goes to the subgraph, which decides what it finds
    const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { items: [Item] @join__field(graph: A) }
type Item @join__type(graph: A, key: "sku") @join__type(graph: B, key: "sku") {
  sku: String
  name: String @join__field(graph: B)
}
"#;
    let (sent, out) = run_sent(
        SDL,
        "{ items { name } }",
        r#"{"data":{"items":[{"__typename":"Item","sku":null}]}}"#,
        r#"{"data":{"_entities":[{"name":"none"}]}}"#,
    );
    let entities = sent.iter().find(|b| b.contains("_entities"));
    let entities = entities.expect("the entity is sent");
    assert!(
        entities.contains(r#"[{"__typename":"Item","sku":null}]"#),
        "{entities}"
    );
    assert_eq!(out, r#"{"data":{"items":[{"name":"none"}]}}"#);
}

#[test]
fn a_requires_input_under_a_per_type_alias_is_read_as_laid_out_there() {
    // `f` is `X` on `P` and `Y` on `Q`: the `f { k }` `P.n` requires goes under an alias for
    // `P`'s type, beside `Q`'s plain `f { z }`. `k` is read below the alias, not as `Q`'s `f`
    const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { items: [Item!]! @join__field(graph: A) }
union Item @join__type(graph: A) @join__unionMember(graph: A, member: "P") @join__unionMember(graph: A, member: "Q") = P | Q
type P @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  f: X @join__field(graph: A) @join__field(graph: B, external: true)
  n: String @join__field(graph: B, requires: "f { k }")
}
type Q @join__type(graph: A) { f: Y }
type X @join__type(graph: A) @join__type(graph: B) { k: String }
type Y @join__type(graph: A) { z: String }
"#;
    let (sent, out) = run_sent(
        SDL,
        "{ items { ... on P { n } ... on Q { f { z } } } }",
        r#"{"data":{"items":[{"__typename":"P","id":"1","f_811c9dc5_1":{"k":"k1"}},{"__typename":"Q","f":{"z":"z1"}}]}}"#,
        r#"{"data":{"_entities":[{"n":"n1"}]}}"#,
    );
    let root = sent.iter().find(|b| !b.contains("_entities")).unwrap();
    assert!(root.contains("f_811c9dc5_1:f{k}"), "{root}");
    let entities = sent.iter().find(|b| b.contains("_entities")).unwrap();
    assert!(entities.contains(r#""f":{"k":"k1"}"#), "{entities}");
    assert_eq!(out, r#"{"data":{"items":[{"n":"n1"},{"f":{"z":"z1"}}]}}"#);
}

#[test]
fn an_object_known_only_as_the_interface_gets_a_repeated_key_once() {
    // `v` at a conditional place of one type and at one every type gets: an object with no
    // `__typename`, or the interface's, takes the unguarded place only, never both
    const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
}
type Query @join__type(graph: A) { things: [Thing] @join__field(graph: A) }
interface Thing @join__type(graph: A) { v: Int! }
type Left implements Thing @join__type(graph: A) @join__implements(graph: A, interface: "Thing") { v: Int! }
type Right implements Thing @join__type(graph: A) @join__implements(graph: A, interface: "Thing") { v: Int! }
"#;
    let q = "query($c: Boolean!) { things { ... on Left { v @include(if: $c) } v } }";
    let body = r#"{"data":{"things":[{"v":1},{"__typename":"Thing","v":2},{"__typename":"Left","v":3},{"__typename":"Right","v":4}]}}"#;
    for c in ["true", "false"] {
        let vars = format!(r#"{{"c":{c}}}"#);
        let out = run_on(SDL, q.into(), vars.as_bytes(), body);
        assert_eq!(
            out, r#"{"data":{"things":[{"v":1},{"v":2},{"v":3},{"v":4}]}}"#,
            "c: {c}"
        );
    }
}

const SHELVES: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) @join__type(graph: B) { bin: Bin @join__field(graph: A) box: Box @join__field(graph: A) }
interface Shelf @join__type(graph: A) { item: Media }
type Bin implements Shelf @join__implements(graph: A, interface: "Shelf") @join__type(graph: A) { item: Film }
type Box implements Shelf @join__implements(graph: A, interface: "Shelf") @join__type(graph: A) { item: Book }
interface Media @join__type(graph: A) { id: ID! }
type Film implements Media @join__implements(graph: A, interface: "Media") @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") { id: ID! price: Int @join__field(graph: B) }
type Book implements Media @join__implements(graph: A, interface: "Media") @join__type(graph: A) { id: ID! pages: Int }
"#;

/// `bin` is a `Bin` whatever happens, so its `__typename` isn't asked for. What's fetched below
/// `... on Bin` goes to its item all the same
#[test]
fn a_type_condition_holds_for_an_object_that_can_be_nothing_else() {
    for (query, vars, bin) in [
        (
            "{ bin { ...F } } fragment F on Shelf { ... on Bin { item { price } } }",
            "{}",
            r#""#,
        ),
        // asked for by the client, but not this time
        (
            "query($a: Boolean!) { bin { ...F __typename @include(if: $a) } } fragment F on Shelf { ... on Bin { item { price } } }",
            r#"{"a":false}"#,
            r#""#,
        ),
        (
            "query($a: Boolean!) { bin { ...F __typename @include(if: $a) } } fragment F on Shelf { ... on Bin { item { price } } }",
            r#"{"a":true}"#,
            r#","__typename":"Bin""#,
        ),
    ] {
        let root = format!(r#"{{"data":{{"bin":{{"item":{{"__typename":"Film","id":"1"}}{bin}}}}}}}"#);
        let price = r#"{"data":{"_entities":[{"price":3}]}}"#;
        let (_, out) = run_sent_with(SHELVES, query, vars.as_bytes(), &root, price);
        let right = format!(r#"{{"data":{{"bin":{{"item":{{"price":3}}{bin}}}}}}}"#);
        assert_eq!(out, right, "{query} {vars}");
    }
}
