//! Runs operations against the in-process subgraphs and checks the client response.

use std::sync::OnceLock;

use hive_router::executor::execution::plan::{OperationRun, PreparedRequest};
use hive_router::query_planner::planner::{op, plan, print, schema};

struct Env {
    runtime: tokio::runtime::Runtime,
    port: u16,
    sdl: &'static str,
}

fn env() -> &'static Env {
    static ENV: OnceLock<Env> = OnceLock::new();
    ENV.get_or_init(|| {
        hive_router::init_rustls_crypto_provider();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        runtime.block_on(async {
            std::env::set_var("HOST", "127.0.0.1");
            std::mem::forget(subgraphs::start_subgraphs_server(Some(port)));
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        });
        let sdl = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../e2e/supergraph.graphql"
        ))
        .unwrap();
        Env {
            runtime,
            port,
            sdl: Box::leak(sdl.into_boxed_str()),
        }
    })
}

/// The client response, and the subgraphs asked, in order
fn run(query: &str, variables: &[u8]) -> (String, Vec<String>) {
    let env = env();
    let s = schema::load(env.sdl).unwrap();
    let o = op::parse(query, &s).unwrap();
    let p = plan::plan(&s, &o);
    let reqs = print::requests(&p);
    let program = hive_router::executor::program::build(&s, &p, &reqs);
    let mut run = OperationRun::new(&program, &s, variables);
    let client = reqwest::Client::new();
    let mut out = Vec::new();
    let mut asked = Vec::new();
    while !run.is_done() {
        out.clear();
        run.prepare_ready_requests(&mut out);
        for PreparedRequest {
            ticket: request,
            body,
        } in out.drain(..)
        {
            let sg = program.requests[run.request_of(request) as usize]
                .sg_name
                .to_string();
            let url = format!("http://127.0.0.1:{}/{sg}", env.port);
            let got = env.runtime.block_on(async {
                client
                    .post(&url)
                    .header("content-type", "application/json")
                    .body(body)
                    .send()
                    .await
                    .unwrap()
                    .bytes()
                    .await
                    .unwrap()
            });
            asked.push(sg);
            run.complete(request, got);
        }
    }
    (String::from_utf8(run.finish().0).unwrap(), asked)
}

#[test]
fn skip_false_include_true_keeps_the_field() {
    let q = "query($skip: Boolean!, $include: Boolean!) { me { name reviews { product { upc name @skip(if: $skip) @include(if: $include) } } } }";
    let (out, asked) = run(q, br#"{"skip":false,"include":true}"#);
    assert!(out.contains("\"name\":\"Table\""), "{out} {asked:?}");
}

#[test]
fn nothing_fetched_gives_empty_data() {
    let q = "query($a: Boolean!) { me @include(if: $a) @skip(if: $a) { name } }";
    let (out, asked) = run(q, br#"{"a":true}"#);
    assert_eq!(out, r#"{"data":{}}"#);
    assert!(asked.is_empty());
}

#[test]
fn query_under_a_mutation_result_goes_to_its_owner_only_when_on() {
    let q = "mutation($q: Boolean!) { reentryTest { ok query @include(if: $q) { me { id } } } }";
    let (out, asked) = run(q, br#"{"q":true}"#);
    assert!(out.contains(r#""me":{"id":"1"}"#), "{out} {asked:?}");
    assert_eq!(asked, ["products", "accounts"]);
    let (out, asked) = run(q, br#"{"q":false}"#);
    assert!(!out.contains("query"), "{out}");
    assert_eq!(asked, ["products"]);
}
