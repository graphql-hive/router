//! The pipeline end to end, in process: the planner plans, the executor runs, subgraph bodies are
//! recorded once from the in-process bench subgraphs and replayed.
//!
//! ```text
//! cargo bench -p hive-router --bench pipeline -- [filter] [--iters N]
//! ```
//!
//! Checks the client output against `benches/fixtures/<workload>/output.json` (the current
//! pipeline's output, byte for byte) before timing. Prints per request: cold (parse + plan +
//! print, program build, first run) and warm (CPU time p50/p10/p90, allocations, peak bytes).

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use hive_router::executor::execution::plan::{OperationRun, PreparedRequest};
use hive_router::executor::variables::CoercedVariables;
use hive_router::query_planner::planner::{op, plan, print, schema};

struct Counting;
static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static FINISH_NS: AtomicUsize = AtomicUsize::new(0);
static COMPLETE_NS: AtomicUsize = AtomicUsize::new(0);
static READY_NS: AtomicUsize = AtomicUsize::new(0);
static TRACING: AtomicBool = AtomicBool::new(false);
static TRACES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
thread_local! {
    static IN_TRACE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `TRACE_ALLOCS=1`: where the allocations of the last warm request come from
fn trace() {
    if !TRACING.load(Ordering::Relaxed) || IN_TRACE.with(|t| t.replace(true)) {
        return;
    }
    let bt = std::backtrace::Backtrace::force_capture().to_string();
    let frame = bt
        .lines()
        .filter(|l| {
            (l.contains("hive_router::executor::program::")
                || l.contains("hive_router::query_planner::planner::"))
                && !l.contains("alloc::")
                && !l.contains("core::")
        })
        .take(3)
        .collect::<Vec<_>>()
        .join(" <- ");
    let frame = if frame.is_empty() {
        bt.lines()
            .filter(|l| {
                !l.contains(" at ")
                    && !l.contains("backtrace")
                    && !l.contains("pipeline::trace")
                    && !l.contains("GlobalAlloc")
            })
            .take(6)
            .collect::<Vec<_>>()
            .join(" <- ")
    } else {
        frame
    };
    TRACES.lock().unwrap().push(frame);
    IN_TRACE.with(|t| t.set(false));
}

#[global_allocator]
static GLOBAL: Counting = Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) && !IN_TRACE.with(|t| t.get()) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            trace();
            let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(live, Ordering::Relaxed);
        }
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if COUNTING.load(Ordering::Relaxed) {
            LIVE.fetch_sub(
                layout.size().min(LIVE.load(Ordering::Relaxed)),
                Ordering::Relaxed,
            );
        }
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new: usize) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) && !IN_TRACE.with(|t| t.get()) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            trace();
            let live = LIVE.fetch_add(new, Ordering::Relaxed) + new;
            LIVE.fetch_sub(layout.size().min(live), Ordering::Relaxed);
            PEAK.fetch_max(live, Ordering::Relaxed);
        }
        System.realloc(ptr, layout, new)
    }
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

struct Workload {
    name: &'static str,
    sdl: &'static str,
    query: &'static str,
    variables: &'static [u8],
    reference: Option<Vec<u8>>,
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let iters: usize = args
        .iter()
        .position(|a| a == "--iters")
        .and_then(|i| args.get(i + 1))
        .map(|v| v.parse().unwrap())
        .unwrap_or(2000);
    let filters: Vec<&String> = args
        .iter()
        .enumerate()
        .filter(|(i, a)| !a.starts_with("--") && (*i == 0 || args[i - 1] != "--iters"))
        .map(|(_, a)| a)
        .collect();
    let selected = |n: &str| filters.is_empty() || filters.iter().any(|f| n.contains(f.as_str()));
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("benches/fixtures");
    let read = |p: &str| leak(std::fs::read_to_string(root.join(p)).unwrap());

    let workloads = [
        Workload {
            name: "bench_op",
            sdl: read("bench/supergraph.graphql"),
            query: read("bench/operation.graphql"),
            variables: b"",
            reference: std::fs::read(fixtures.join("bench_op/output.json")).ok(),
        },
        Workload {
            name: "search",
            sdl: read("e2e/src/issues/supergraph.1309.graphql"),
            query: "{ listings { id rank pet { __typename id name ... on Cat { whiskers } ... on Dog { tricks } } } }",
            variables: b"",
            reference: std::fs::read(fixtures.join("search/output.json")).ok(),
        },
    ];

    hive_router::init_rustls_crypto_provider();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let _server = runtime.block_on(async {
        std::env::set_var("HOST", "127.0.0.1");
        let server = subgraphs::start_subgraphs_server(Some(port));
        tokio::time::sleep(Duration::from_millis(300)).await;
        server
    });
    let client = reqwest::Client::new();

    for w in workloads.iter().filter(|w| selected(w.name)) {
        let s = schema::load(w.sdl).unwrap();
        let o = op::parse(w.query, &s).unwrap();
        let p = plan::plan(&s, &o);
        let reqs = print::requests(&p);
        let program = build(&s, &p, &reqs);
        // `PROFILE_BUILD=N`: only build the program N times, for a profiler
        if let Some(n) = std::env::var("PROFILE_BUILD")
            .ok()
            .and_then(|n| n.parse::<usize>().ok())
        {
            ALLOCS.store(0, Ordering::Relaxed);
            COUNTING.store(true, Ordering::Relaxed);
            TRACING.store(std::env::var("TRACE_ALLOCS").is_ok(), Ordering::Relaxed);
            std::hint::black_box(build(&s, &p, &reqs));
            COUNTING.store(false, Ordering::Relaxed);
            TRACING.store(false, Ordering::Relaxed);
            println!(
                "{}: build allocations {}",
                w.name,
                ALLOCS.load(Ordering::Relaxed)
            );
            print_traces();
            let t = Instant::now();
            for _ in 0..n {
                std::hint::black_box(build(&s, &p, &reqs));
            }
            println!("{}: build {:?}", w.name, t.elapsed() / n as u32);
            continue;
        }

        let names = program.vars.iter().map(|v| &*v.name);
        let variables = CoercedVariables::unchecked_for(names, w.variables);

        // record the bodies, keyed by request body
        let mut bodies: Vec<Option<(Vec<u8>, Bytes)>> = vec![None; program.requests.len()];
        let output = {
            let mut run = OperationRun::with_variables(&program, &s, &variables);
            let mut out = Vec::new();
            while !run.is_done() {
                out.clear();
                run.prepare_ready_requests(&mut out);
                for PreparedRequest {
                    ticket: request,
                    body,
                } in out.drain(..)
                {
                    let r = &program.requests[run.request_of(request) as usize];
                    let url = format!("http://127.0.0.1:{port}/{}", r.sg_name);
                    let got = runtime.block_on(async {
                        client
                            .post(&url)
                            .header("content-type", "application/json")
                            .body(body.clone())
                            .send()
                            .await
                            .unwrap()
                            .bytes()
                            .await
                            .unwrap()
                    });
                    if std::env::var("SHOW_REQUESTS").is_ok() {
                        println!(
                            "> {}: {}\n< {}",
                            r.sg_name,
                            String::from_utf8_lossy(&body),
                            String::from_utf8_lossy(&got[..got.len().min(400)])
                        );
                    }
                    // a request sent in parts has a ticket per part, past the requests
                    if bodies.len() <= request.index() {
                        bodies.resize(request.index() + 1, None);
                    }
                    bodies[request.index()] = Some((body, got.clone()));
                    run.complete(request, got);
                }
            }
            run.finish().0
        };
        let (sent, got) = bodies
            .iter()
            .flatten()
            .fold((0, 0), |(a, b), (s, g)| (a + s.len(), b + g.len()));
        println!(
            "  {} requests, {sent} bytes sent, {got} bytes received",
            bodies.iter().flatten().count()
        );
        match &w.reference {
            Some(r) if r.trim_ascii() == output.as_slice() => {
                println!("{}: output matches the reference", w.name)
            }
            Some(r) => {
                let r = r.trim_ascii();
                let at = r
                    .iter()
                    .zip(&output)
                    .position(|(a, b)| a != b)
                    .unwrap_or(r.len().min(output.len()));
                let from = at.saturating_sub(120);
                println!(
                    "{}: OUTPUT DIFFERS at byte {at}\n  want …{}\n  got  …{}",
                    w.name,
                    String::from_utf8_lossy(&r[from..(at + 120).min(r.len())]),
                    String::from_utf8_lossy(&output[from..(at + 120).min(output.len())])
                );
                if std::env::var("SHOW_OUTPUT").is_ok() {
                    println!("{}", String::from_utf8_lossy(&output));
                }
                continue;
            }
            None => println!(
                "{}: no reference\n{}",
                w.name,
                String::from_utf8_lossy(&output)
            ),
        }

        // cold
        let mut cold = Vec::new();
        for _ in 0..50 {
            let t0 = Instant::now();
            let o = op::parse(w.query, &s).unwrap();
            let p = plan::plan(&s, &o);
            let reqs = print::requests(&p);
            let t1 = Instant::now();
            let program = build(&s, &p, &reqs);
            let t2 = Instant::now();
            let out = replay(&program, &s, &variables, &bodies);
            let t3 = Instant::now();
            assert_eq!(out, output);
            cold.push((t1 - t0, t2 - t1, t3 - t2));
        }
        cold.sort_by_key(|c| c.0 + c.1 + c.2);
        let (a, b, c) = cold[cold.len() / 2];
        println!(
            "  cold: parse+plan+print {:?}, build {:?}, first run {:?}: {:.1}% over the planner",
            a,
            b,
            c,
            (b + c).as_secs_f64() * 100.0 / a.as_secs_f64()
        );

        // plan memory: bytes the built program keeps
        let o = op::parse(w.query, &s).unwrap();
        let p = plan::plan(&s, &o);
        let reqs = print::requests(&p);
        LIVE.store(0, Ordering::Relaxed);
        COUNTING.store(true, Ordering::Relaxed);
        let kept = build(&s, &p, &reqs);
        COUNTING.store(false, Ordering::Relaxed);
        let reqs_bytes: usize = reqs.iter().map(|r| r.text.len()).sum();
        println!(
            "  plan memory: program {} bytes, of which request text {} bytes",
            LIVE.load(Ordering::Relaxed),
            reqs_bytes
        );
        drop(kept);

        // warm
        for _ in 0..100 {
            replay(&program, &s, &variables, &bodies);
        }
        FINISH_NS.store(0, Ordering::Relaxed);
        COMPLETE_NS.store(0, Ordering::Relaxed);
        READY_NS.store(0, Ordering::Relaxed);
        let mut times = Vec::with_capacity(iters);
        let (mut allocs, mut peak) = (0, 0);
        for i in 0..iters {
            let count = i == iters - 1;
            if count {
                ALLOCS.store(0, Ordering::Relaxed);
                LIVE.store(0, Ordering::Relaxed);
                PEAK.store(0, Ordering::Relaxed);
                COUNTING.store(true, Ordering::Relaxed);
                TRACING.store(std::env::var("TRACE_ALLOCS").is_ok(), Ordering::Relaxed);
            }
            let t = Instant::now();
            let out = replay(&program, &s, &variables, &bodies);
            times.push(t.elapsed());
            if count {
                COUNTING.store(false, Ordering::Relaxed);
                TRACING.store(false, Ordering::Relaxed);
                print_traces();
                allocs = ALLOCS.load(Ordering::Relaxed);
                peak = PEAK.load(Ordering::Relaxed);
            }
            std::hint::black_box(out);
        }
        let finish = Duration::from_nanos((FINISH_NS.load(Ordering::Relaxed) / iters) as u64);
        let complete = Duration::from_nanos((COMPLETE_NS.load(Ordering::Relaxed) / iters) as u64);
        let ready = Duration::from_nanos((READY_NS.load(Ordering::Relaxed) / iters) as u64);
        times.sort();
        let pct = |p: usize| times[times.len() * p / 100];
        println!(
            "  warm: p50 {:?} p10 {:?} p90 {:?} (requests {:?}, parsing and merging {:?}, writing {:?}), {} allocations, peak {} bytes, output {} bytes",
            pct(50),
            pct(10),
            pct(90),
            ready,
            complete,
            finish,
            allocs,
            peak,
            output.len()
        );
    }
}

fn print_traces() {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for t in TRACES.lock().unwrap().drain(..) {
        *counts.entry(t).or_default() += 1;
    }
    let mut counts: Vec<_> = counts.into_iter().collect();
    counts.sort_by_key(|c| std::cmp::Reverse(c.1));
    for (t, c) in counts.iter().take(25) {
        println!("  {c:5} {t}");
    }
}

fn replay(
    program: &hive_router::executor::program::ExecutionProgram,
    s: &schema::Schema,
    variables: &CoercedVariables,
    bodies: &[Option<(Vec<u8>, Bytes)>],
) -> Vec<u8> {
    let mut run = OperationRun::with_variables(program, s, variables);
    let mut out = Vec::new();
    while !run.is_done() {
        out.clear();
        let t = Instant::now();
        run.prepare_ready_requests(&mut out);
        READY_NS.fetch_add(t.elapsed().as_nanos() as usize, Ordering::Relaxed);
        for PreparedRequest {
            ticket: request,
            body,
        } in out.drain(..)
        {
            let (sent, got) = bodies[request.index()].as_ref().expect("a recorded body");
            debug_assert_eq!(sent, &body);
            let got = got.clone();
            let t = Instant::now();
            run.complete(request, got);
            COMPLETE_NS.fetch_add(t.elapsed().as_nanos() as usize, Ordering::Relaxed);
        }
    }
    let t = Instant::now();
    let out = run.finish().0;
    FINISH_NS.fetch_add(t.elapsed().as_nanos() as usize, Ordering::Relaxed);
    out
}

/// `REUSE=1` builds with entity reuse on
fn build(
    s: &hive_router::query_planner::planner::schema::Schema,
    p: &hive_router::query_planner::planner::plan::Plan,
    reqs: &[hive_router::query_planner::planner::print::Request],
) -> hive_router::executor::program::ExecutionProgram {
    if std::env::var("REUSE").is_ok_and(|v| v == "1") {
        hive_router::executor::program::build_with_reuse(s, p, reqs)
    } else {
        hive_router::executor::program::build(s, p, reqs)
    }
}
