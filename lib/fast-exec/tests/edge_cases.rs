//! Odd shapes, answered by hand: no subgraph server.

use bytes::Bytes;
use fast_exec::{Outgoing, Run};
use fast_qp::{op, plan, print, schema};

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
    let program = fast_exec::build(&s, &p, &reqs);
    let mut run = Run::new(&program, &s, variables);
    let mut out = Vec::new();
    while !run.is_done() {
        out.clear();
        run.ready(&mut out);
        for Outgoing { request, .. } in out.drain(..) {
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
    let s = schema::load(SDL).unwrap();
    let o = op::parse("{ t { x } }", &s).unwrap();
    let p = plan::plan(&s, &o);
    let reqs = print::requests(&p);
    let program = fast_exec::build(&s, &p, &reqs);
    let mut run = Run::new(&program, &s, b"{}");
    let (mut out, mut sent) = (Vec::new(), Vec::new());
    while !run.is_done() {
        out.clear();
        run.ready(&mut out);
        for Outgoing { request, body } in out.drain(..) {
            let body = String::from_utf8(body).unwrap();
            let answer = if body.contains("_entities") {
                r#"{"data":{"_entities":[{"x":"ok"}]}}"#
            } else {
                r#"{"data":{"t":{"__typename":"T","list":[{"id":"1","extra":"e"}]}}}"#
            };
            sent.push(body);
            run.complete(request, Bytes::from(answer));
        }
    }
    let entities = sent.iter().find(|b| b.contains("_entities")).unwrap();
    assert!(entities.contains(r#""extra":"e""#), "{entities}");
    assert_eq!(
        String::from_utf8(run.finish().0).unwrap(),
        r#"{"data":{"t":{"x":"ok"}}}"#
    );
}
