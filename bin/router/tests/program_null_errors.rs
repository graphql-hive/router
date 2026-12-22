//! A null in a non-null position gets a "Cannot return null" error at the path where it
//! started, unless an error already explains it: one at its path, above it or below it, or a
//! fetch that failed above it. No subgraph server: bodies are answered by hand.

use bytes::Bytes;
use hive_router::executor::execution::plan::{OperationRun, PreparedRequest};
use hive_router::query_planner::planner::{op, plan, print, schema};

const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
}
type Query @join__type(graph: A) {
  me: User @join__field(graph: A)
  users: [User!] @join__field(graph: A)
  review: Review @join__field(graph: A)
  weights: [[Int!]] @join__field(graph: A)
  strict: [[Foo!]!]! @join__field(graph: A)
  nullable: [[Foo]] @join__field(graph: A)
  boundary: [[Foo!]!] @join__field(graph: A)
  mixed: [Foo!]! @join__field(graph: A)
  strictUser: User! @join__field(graph: A)
  nullableUser: User @join__field(graph: A)
}
type Foo @join__type(graph: A) { name: String! nick: String }
type User @join__type(graph: A) { id: ID! username: String role: Role! email: String! }
type Review @join__type(graph: A) { id: ID! author: User! subject: Item! }
type Product @join__type(graph: A) { upc: String! }
type Secret @join__type(graph: A) @inaccessible { upc: String! }
union Item @join__type(graph: A) @join__unionMember(graph: A, member: "Product") @join__unionMember(graph: A, member: "Secret") = Product | Secret
enum Role @join__type(graph: A) { ADMIN MEMBER }
"#;

/// The client response when the one subgraph answers `{"data":<data>}`
fn run(query: &str, data: &str) -> String {
    run_on(SDL, query, |_, _| Ok(format!(r#"{{"data":{data}}}"#)))
}

/// Runs `query` on `sdl`. `answer(subgraph, is_entity_call)` gives a body, or `Err` to fail
/// the request with that message.
fn run_on(
    sdl: &'static str,
    query: &str,
    answer: impl Fn(&str, bool) -> Result<String, &'static str>,
) -> String {
    let s = schema::load(sdl).unwrap();
    let query: &'static str = Box::leak(query.to_string().into_boxed_str());
    let o = op::parse(query, &s).unwrap();
    let p = plan::plan(&s, &o);
    let reqs = print::requests(&p);
    let program = hive_router::executor::program::build(&s, &p, &reqs);
    let mut run = OperationRun::new(&program, &s, b"{}");
    let mut out = Vec::new();
    while !run.is_done() {
        out.clear();
        run.prepare_ready_requests(&mut out);
        for PreparedRequest {
            ticket: request,
            body,
        } in out.drain(..)
        {
            let sg = &*program.requests[run.request_of(request) as usize].sg_name;
            let entities = String::from_utf8_lossy(&body).contains("_entities");
            match answer(sg, entities) {
                Ok(body) => {
                    run.complete(request, Bytes::from(body));
                }
                Err(message) => run.fail(request, message),
            }
        }
    }
    String::from_utf8(run.finish().0).unwrap()
}

fn null_error(field: &str, path: &str) -> String {
    format!(
        r#"{{"message":"Cannot return null for non-nullable field {field}.","path":{path},"extensions":{{"code":"NON_NULL_VIOLATION"}}}}"#
    )
}

#[test]
fn nested_list_nullability_matrix() {
    let ok = r#"{"name":"a","nick":"b"}"#;
    let cases = [
        (
            "strict / valid",
            "strict",
            format!("[[{ok}]]"),
            format!(r#"{{"data":{{"strict":[[{ok}]]}}}}"#),
        ),
        (
            "strict / nullable leaf",
            "strict",
            r#"[[{"name":"a","nick":null}]]"#.into(),
            r#"{"data":{"strict":[[{"name":"a","nick":null}]]}}"#.into(),
        ),
        (
            "strict / non-null leaf",
            "strict",
            r#"[[{"name":null,"nick":"b"}]]"#.into(),
            format!(
                r#"{{"data":null,"errors":[{}]}}"#,
                null_error("Foo.name", r#"["strict",0,0,"name"]"#)
            ),
        ),
        (
            "strict / null object",
            "strict",
            "[[null]]".into(),
            format!(
                r#"{{"data":null,"errors":[{}]}}"#,
                null_error("Query.strict", r#"["strict",0,0]"#)
            ),
        ),
        (
            "strict / null inner list",
            "strict",
            "[null]".into(),
            format!(
                r#"{{"data":null,"errors":[{}]}}"#,
                null_error("Query.strict", r#"["strict",0]"#)
            ),
        ),
        (
            "strict / null outer list",
            "strict",
            "null".into(),
            format!(
                r#"{{"data":null,"errors":[{}]}}"#,
                null_error("Query.strict", r#"["strict"]"#)
            ),
        ),
        (
            "strict / late null item",
            "strict",
            format!("[[{ok},null]]"),
            format!(
                r#"{{"data":null,"errors":[{}]}}"#,
                null_error("Query.strict", r#"["strict",0,1]"#)
            ),
        ),
        (
            "strict / late null inner list",
            "strict",
            format!("[[{ok}],null]"),
            format!(
                r#"{{"data":null,"errors":[{}]}}"#,
                null_error("Query.strict", r#"["strict",1]"#)
            ),
        ),
        (
            "nullable / valid",
            "nullable",
            format!("[[{ok}]]"),
            format!(r#"{{"data":{{"nullable":[[{ok}]]}}}}"#),
        ),
        (
            "nullable / nullable leaf",
            "nullable",
            r#"[[{"name":"a","nick":null}]]"#.into(),
            r#"{"data":{"nullable":[[{"name":"a","nick":null}]]}}"#.into(),
        ),
        (
            "nullable / non-null leaf",
            "nullable",
            r#"[[{"name":null,"nick":"b"}]]"#.into(),
            format!(
                r#"{{"data":{{"nullable":[[null]]}},"errors":[{}]}}"#,
                null_error("Foo.name", r#"["nullable",0,0,"name"]"#)
            ),
        ),
        (
            "nullable / null object",
            "nullable",
            "[[null]]".into(),
            r#"{"data":{"nullable":[[null]]}}"#.into(),
        ),
        (
            "nullable / null inner list",
            "nullable",
            format!("[[{ok}],null]"),
            format!(r#"{{"data":{{"nullable":[[{ok}],null]}}}}"#),
        ),
        (
            "nullable / null outer list",
            "nullable",
            "null".into(),
            r#"{"data":{"nullable":null}}"#.into(),
        ),
        (
            "boundary / non-null leaf",
            "boundary",
            r#"[[{"name":null,"nick":"b"}]]"#.into(),
            format!(
                r#"{{"data":{{"boundary":null}},"errors":[{}]}}"#,
                null_error("Foo.name", r#"["boundary",0,0,"name"]"#)
            ),
        ),
        (
            "boundary / null inner list",
            "boundary",
            "[null]".into(),
            format!(
                r#"{{"data":{{"boundary":null}},"errors":[{}]}}"#,
                null_error("Query.boundary", r#"["boundary",0]"#)
            ),
        ),
        (
            "mixed / valid",
            "mixed",
            format!("[{ok}]"),
            format!(r#"{{"data":{{"mixed":[{ok}]}}}}"#),
        ),
        (
            "mixed / nullable leaf",
            "mixed",
            r#"[{"name":"a","nick":null}]"#.into(),
            r#"{"data":{"mixed":[{"name":"a","nick":null}]}}"#.into(),
        ),
        (
            "mixed / non-null leaf",
            "mixed",
            r#"[{"name":null,"nick":"b"}]"#.into(),
            format!(
                r#"{{"data":null,"errors":[{}]}}"#,
                null_error("Foo.name", r#"["mixed",0,"name"]"#)
            ),
        ),
        (
            "mixed / null object",
            "mixed",
            "[null]".into(),
            format!(
                r#"{{"data":null,"errors":[{}]}}"#,
                null_error("Query.mixed", r#"["mixed",0]"#)
            ),
        ),
        (
            "mixed / null outer list",
            "mixed",
            "null".into(),
            format!(
                r#"{{"data":null,"errors":[{}]}}"#,
                null_error("Query.mixed", r#"["mixed"]"#)
            ),
        ),
        (
            "mixed / late null item",
            "mixed",
            format!("[{ok},null]"),
            format!(
                r#"{{"data":null,"errors":[{}]}}"#,
                null_error("Query.mixed", r#"["mixed",1]"#)
            ),
        ),
    ];
    let mut failed = Vec::new();
    for (name, field, input, expected) in cases {
        let out = run(
            &format!("{{ {field} {{ name nick }} }}"),
            &format!(r#"{{"{field}":{input}}}"#),
        );
        if out != expected {
            failed.push(format!("{name}\n   got:  {out}\n   want: {expected}"));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[test]
fn missing_non_null_field_bubbles() {
    let cases = [
        (
            "strict parent / missing email",
            "strictUser",
            r#"{"id":"1"}"#,
            format!(
                r#"{{"data":null,"errors":[{}]}}"#,
                null_error("User.email", r#"["strictUser","email"]"#)
            ),
        ),
        (
            "nullable parent / missing email",
            "nullableUser",
            r#"{"id":"1"}"#,
            format!(
                r#"{{"data":{{"nullableUser":null}},"errors":[{}]}}"#,
                null_error("User.email", r#"["nullableUser","email"]"#)
            ),
        ),
        (
            "fully materialized",
            "strictUser",
            r#"{"id":"1","email":"a@x.test"}"#,
            r#"{"data":{"strictUser":{"id":"1","email":"a@x.test"}}}"#.into(),
        ),
    ];
    let mut failed = Vec::new();
    for (name, field, input, expected) in cases {
        let out = run(
            &format!("{{ {field} {{ id email }} }}"),
            &format!(r#"{{"{field}":{input}}}"#),
        );
        if out != expected {
            failed.push(format!("{name}\n   got:  {out}\n   want: {expected}"));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[test]
fn null_in_non_null_position_gets_an_error() {
    let cases = [
        ("nullable fields don't complain", "{ me { username } users { username } }", r#"{"me":{"username":null},"users":[{},{"username":null}]}"#, r#"{"data":{"me":{"username":null},"users":[{"username":null},{"username":null}]}}"#.to_string()),
        ("aliased field that's just not there", "{ viewer: me { id username } }", r#"{"viewer":{"username":"ann"}}"#, format!(r#"{{"data":{{"viewer":null}},"errors":[{}]}}"#, null_error("User.id", r#"["viewer","id"]"#))),
        ("two nullable branches, one error each", "{ me { id } other: me { id } }", r#"{"me":{"id":null},"other":{"id":null}}"#, format!(r#"{{"data":{{"me":null,"other":null}},"errors":[{},{}]}}"#, null_error("User.id", r#"["me","id"]"#), null_error("User.id", r#"["other","id"]"#))),
        ("goes up through a non-null author, still one error at the bottom", "{ review { author { id } } }", r#"{"review":{"author":{}}}"#, format!(r#"{{"data":{{"review":null}},"errors":[{}]}}"#, null_error("User.id", r#"["review","author","id"]"#))),
        ("last list item is null", "{ users { id } }", r#"{"users":[{"id":"a"},{"id":"b"},null]}"#, format!(r#"{{"data":{{"users":null}},"errors":[{}]}}"#, null_error("Query.users", r#"["users",2]"#))),
        ("inner list dies, outer list lives", "{ weights }", r#"{"weights":[[1],[2,null,3]]}"#, format!(r#"{{"data":{{"weights":[[1],null]}},"errors":[{}]}}"#, null_error("Query.weights", r#"["weights",1,1]"#))),
        ("a type the client can't see, in a non-null spot", "{ review { subject { ... on Product { upc } } } }", r#"{"review":{"subject":{"__typename":"Secret","upc":"1"}}}"#, format!(r#"{{"data":{{"review":null}},"errors":[{}]}}"#, null_error("Review.subject", r#"["review","subject"]"#))),
        ("a type the schema doesn't have, in a non-null spot", "{ review { subject { ... on Product { upc } } } }", r#"{"review":{"subject":{"__typename":"Nope","upc":"1"}}}"#, format!(r#"{{"data":{{"review":null}},"errors":[{}]}}"#, null_error("Review.subject", r#"["review","subject"]"#))),
        ("an invalid enum value gets its own error, with a path", "{ me { role } }", r#"{"me":{"role":"BOSS"}}"#, r#"{"data":{"me":null},"errors":[{"message":"Value is not a valid enum value","path":["me","role"]}]}"#.to_string()),
        ("a plain value where a non-null object goes", "{ review { author { id } } }", r#"{"review":{"author":"x"}}"#, format!(r#"{{"data":{{"review":null}},"errors":[{}]}}"#, null_error("Review.author", r#"["review","author"]"#))),
        ("a list where a non-null object goes", "{ review { author { id } } }", r#"{"review":{"author":[{"id":"1"}]}}"#, format!(r#"{{"data":{{"review":null}},"errors":[{}]}}"#, null_error("Review.author", r#"["review","author"]"#))),
        ("an aliased null names the field, the path has the alias", "{ me { ident: id } }", r#"{"me":{}}"#, format!(r#"{{"data":{{"me":null}},"errors":[{}]}}"#, null_error("User.id", r#"["me","ident"]"#))),
        ("a non-null root field that's missing", "{ strictUser { id } }", "{}", format!(r#"{{"data":null,"errors":[{}]}}"#, null_error("Query.strictUser", r#"["strictUser"]"#))),
    ];
    let mut failed = Vec::new();
    for (name, query, data, expected) in cases {
        let out = run(query, data);
        if out != expected {
            failed.push(format!("{name}\n   got:  {out}\n   want: {expected}"));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

const ENTITIES: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) @join__type(graph: B) {
  me: User @join__field(graph: A)
  req: User! @join__field(graph: A)
  users: [User!] @join__field(graph: A)
  other: User @join__field(graph: B)
}
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  email: String! @join__field(graph: A)
  name: String! @join__field(graph: B)
}
"#;

const ROOT: &str = r#"{"data":{"me":{"__typename":"User","id":"1"},"users":[{"__typename":"User","id":"1"},{"__typename":"User","id":"2"}]}}"#;

fn offline(sg: &str) -> String {
    format!(
        r#"{{"message":"offline","extensions":{{"code":"SUBGRAPH_REQUEST_FAILURE","serviceName":"{sg}"}}}}"#
    )
}

#[test]
fn entity_nulls_get_an_error() {
    let entities = |e: &'static str| {
        move |_: &str, entity: bool| {
            Ok(if entity {
                e.to_string()
            } else {
                ROOT.to_string()
            })
        }
    };
    let cases = [
        (
            "_entities: [null]",
            "{ me { name } }",
            run_on(
                ENTITIES,
                "{ me { name } }",
                entities(r#"{"data":{"_entities":[null]}}"#),
            ),
            format!(
                r#"{{"data":{{"me":null}},"errors":[{}]}}"#,
                null_error("User.name", r#"["me","name"]"#)
            ),
        ),
        (
            "an entity without the field",
            "{ me { name } }",
            run_on(
                ENTITIES,
                "{ me { name } }",
                entities(r#"{"data":{"_entities":[{}]}}"#),
            ),
            format!(
                r#"{{"data":{{"me":null}},"errors":[{}]}}"#,
                null_error("User.name", r#"["me","name"]"#)
            ),
        ),
        (
            "one null entity in a list",
            "{ users { name } }",
            run_on(
                ENTITIES,
                "{ users { name } }",
                entities(r#"{"data":{"_entities":[{"name":"a"},null]}}"#),
            ),
            format!(
                r#"{{"data":{{"users":null}},"errors":[{}]}}"#,
                null_error("User.name", r#"["users",1,"name"]"#)
            ),
        ),
        (
            "_entities shorter than asked",
            "{ users { name } }",
            run_on(
                ENTITIES,
                "{ users { name } }",
                entities(r#"{"data":{"_entities":[{"name":"a"}]}}"#),
            ),
            format!(
                r#"{{"data":{{"users":null}},"errors":[{}]}}"#,
                null_error("User.name", r#"["users",1,"name"]"#)
            ),
        ),
    ];
    let mut failed = Vec::new();
    for (name, _, out, expected) in cases {
        if out != expected {
            failed.push(format!("{name}\n   got:  {out}\n   want: {expected}"));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[test]
fn a_failed_fetch_explains_the_nulls_under_it() {
    let cases = [
        // the entity call for the whole list fails: its error covers every user
        (
            "fetch failed for the whole list",
            run_on(ENTITIES, "{ users { name } }", |_, entity| {
                if entity {
                    Err("offline")
                } else {
                    Ok(ROOT.into())
                }
            }),
            format!(r#"{{"data":{{"users":null}},"errors":[{}]}}"#, offline("b")),
        ),
        (
            "a failed root fetch covers everything",
            run_on(ENTITIES, "{ req { email } }", |_, _| Err("offline")),
            format!(r#"{{"data":null,"errors":[{}]}}"#, offline("a")),
        ),
        // `other` failed, `me` lost its email on its own: that one still gets an error
        (
            "fetch failed somewhere this null isn't",
            run_on(ENTITIES, "{ me { email } other { id } }", |sg, _| {
                if sg == "b" {
                    Err("offline")
                } else {
                    Ok(r#"{"data":{"me":{}}}"#.into())
                }
            }),
            format!(
                r#"{{"data":{{"me":null,"other":null}},"errors":[{},{}]}}"#,
                offline("b"),
                null_error("User.email", r#"["me","email"]"#)
            ),
        ),
    ];
    let mut failed = Vec::new();
    for (name, out, expected) in cases {
        if out != expected {
            failed.push(format!("{name}\n   got:  {out}\n   want: {expected}"));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// A key the router asks for to fetch the rest isn't the client's: when it's missing, the
/// client hears about the field it asked for, not about the key
#[test]
fn a_missing_key_the_client_didnt_ask_for_gets_no_error_of_its_own() {
    let out = run_on(ENTITIES, "{ me { name } }", |_, entity| {
        Ok(if entity {
            r#"{"data":{"_entities":[{"name":"a"}]}}"#.into()
        } else {
            r#"{"data":{"me":{"__typename":"User"}}}"#.into()
        })
    });
    assert!(!out.contains("User.id"), "{out}");
}

// a subgraph that answers `"data": null` with errors has said why everything it was asked for
// is null: no error of our own for a field it didn't blame (graphql-js only reports the error
// that started a null)
#[test]
fn null_data_with_errors_explains_every_null() {
    let out = run_on(SDL, "{ strictUser { id } mixed { name } }", |_, _| {
        Ok(r#"{"data":null,"errors":[{"message":"boom","path":["mixed"]}]}"#.into())
    });
    assert_eq!(out, r#"{"data":null}"#);
}
