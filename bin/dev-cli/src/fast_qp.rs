use hive_router::query_planner::planner::{check, op, plan, print, schema};

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

// Counts live heap bytes so the bench can report peak heap of a plan.
struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static COUNT: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let n = LIVE.fetch_add(l.size(), Relaxed) + l.size();
        PEAK.fetch_max(n, Relaxed);
        COUNT.fetch_add(1, Relaxed);
        BYTES.fetch_add(l.size(), Relaxed);
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), Relaxed);
        System.dealloc(p, l)
    }
}

#[global_allocator]
static A: Counting = Counting;

fn read(path: &str) -> &'static str {
    let s = std::fs::read_to_string(path).unwrap_or_else(|e| die(&format!("{path}: {e}")));
    Box::leak(s.into_boxed_str())
}

fn die(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(1)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 {
        die("usage: direct-planner plan|bench|check <supergraph> <operation> [--json] [--iters N] [--labels a,b]\n       direct-planner dump <cases.tsv> <out>");
    }
    if args[1] == "dump" {
        return dump(&args[2], &args[3]);
    }
    if args[1] == "bench-set" {
        return bench_set(&args[2], &args[3]);
    }
    let t = Instant::now();
    // --labels a,b: progressive override labels that are on (default: none)
    let labels = args
        .iter()
        .position(|a| a == "--labels")
        .and_then(|i| args.get(i + 1))
        .map_or(Vec::new(), |l| {
            l.split(',')
                .map(|x| &*Box::leak(x.to_string().into_boxed_str()))
                .collect()
        });
    let schema = schema::load_with(read(&args[2]), labels).unwrap_or_else(|e| die(&e));
    let load = t.elapsed();
    let src = read(&args[3]);
    match args[1].as_str() {
        "plan" => {
            let op = op::parse(src, &schema).unwrap_or_else(|e| die(&e));
            let p = plan::plan_with(&schema, &op, reuse());
            let reqs = print::requests(&p);
            print!(
                "{}",
                print::render(&p, &reqs, args.iter().any(|a| a == "--json"))
            );
        }
        "check" => {
            let op = op::parse(src, &schema).unwrap_or_else(|e| die(&e));
            let p = plan::plan_with(&schema, &op, reuse());
            let reqs = print::requests(&p);
            let errors = check::run(&p, &reqs);
            let again = plan::plan_with(&schema, &op, reuse());
            let same = print::render(&again, &print::requests(&again), true)
                == print::render(&p, &reqs, true);
            println!("{}", print::summary(&p));
            println!("determinism: {}", if same { "ok" } else { "FAILED" });
            for e in errors.iter().take(30) {
                println!("  {e}");
            }
            println!(
                "ownership + coverage: {}",
                if errors.is_empty() {
                    "ok".to_string()
                } else {
                    format!("{} errors", errors.len())
                }
            );
            if !errors.is_empty() || !same {
                std::process::exit(2);
            }
        }
        "bench" => {
            let iters = args
                .iter()
                .position(|a| a == "--iters")
                .and_then(|i| args.get(i + 1)?.parse().ok())
                .unwrap_or(50);
            bench(&schema, src, iters, load);
        }
        _ => die("unknown command"),
    }
}

fn bench(schema: &schema::Schema, src: &'static str, iters: usize, load: Duration) {
    let (mut parse, mut plan, mut print, mut total) =
        (Duration::MAX, Duration::MAX, Duration::MAX, Duration::MAX);
    let mut peak = 0;
    for _ in 0..iters {
        let base = LIVE.load(Relaxed);
        PEAK.store(base, Relaxed);
        let t0 = Instant::now();
        let op = op::parse(src, schema).unwrap();
        let t1 = Instant::now();
        let p = plan::plan_with(schema, &op, reuse());
        let t2 = Instant::now();
        peak = PEAK.load(Relaxed) - base;
        let reqs = print::requests(&p);
        let t3 = Instant::now();
        std::hint::black_box(&reqs);
        parse = parse.min(t1 - t0);
        plan = plan.min(t2 - t1);
        total = total.min(t2 - t0);
        print = print.min(t3 - t2);
    }
    let op = op::parse(src, schema).unwrap();
    let p = plan::plan_with(schema, &op, reuse());
    let reqs = print::requests(&p);
    let fields: usize = reqs.iter().map(|r| print::count_fields(&r.text)).sum();
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    println!("schema load        {:>9.3} ms", ms(load));
    println!("parse              {:>9.3} ms", ms(parse));
    println!("plan               {:>9.3} ms", ms(plan));
    println!("parse+plan         {:>9.3} ms   <- headline", ms(total));
    println!("print (not in total){:>8.3} ms", ms(print));
    println!("peak heap parse+plan {:>7} KB", peak / 1024);
    println!("written fields     {:>9}", op.written_fields());
    println!("fields visited     {:>9}", p.stats.visited);
    println!(
        "fragment plans     {:>9} computed, {} reused",
        p.stats.frag_computed, p.stats.frag_reused
    );
    println!(
        "abstract splits    {:>9}, fragment copies on object types {}",
        p.stats.splits, p.stats.object_variants
    );
    println!(
        "sub-selections     {:>9} planned, {} reused",
        p.stats.pieces, p.stats.pieces_reused
    );
    println!(
        "escapes            {:>9} recorded, {} replayed",
        p.stats.recorded, p.stats.replays
    );
    println!("fetches            {:>9}", p.fetches.len());
    println!("requests           {:>9}", reqs.len());
    println!("waves              {:>9}", p.max_wave + 1);
    println!("emitted fields     {:>9}", fields);
    println!("{}", print::summary(&p));
}

/// A plan per corpus case (`name \t supergraph \t operation` lines), as
/// `=== name` then the plan, `ERROR ...` or `PANIC ...`, in case order.
/// One schema per supergraph, supergraphs spread over every core.
fn dump(cases: &str, out: &str) {
    use std::collections::HashMap;
    use std::sync::OnceLock;
    let text = read(cases);
    let rows: Vec<[&str; 3]> = text
        .lines()
        .filter_map(|l| l.splitn(3, '\t').collect::<Vec<_>>().try_into().ok())
        .collect();
    let mut groups: Vec<(&str, Vec<usize>)> = Vec::new();
    let mut at: HashMap<&str, usize> = HashMap::new();
    for (i, [_, sg, _]) in rows.iter().enumerate() {
        let g = *at.entry(sg).or_insert_with(|| {
            groups.push((sg, Vec::new()));
            groups.len() - 1
        });
        groups[g].1.push(i);
    }
    // the biggest first, so one doesn't start last and run alone
    groups.sort_by_key(|(_, v)| std::cmp::Reverse(v.len()));
    let results: Vec<OnceLock<String>> = rows.iter().map(|_| OnceLock::new()).collect();
    let next = AtomicUsize::new(0);
    std::panic::set_hook(Box::new(|_| {}));
    std::thread::scope(|s| {
        for _ in 0..std::thread::available_parallelism().map_or(1, |n| n.get()) {
            s.spawn(|| loop {
                let Some((sg, list)) = groups.get(next.fetch_add(1, Relaxed)) else {
                    return;
                };
                let schema = std::fs::read_to_string(sg)
                    .map_err(|e| e.to_string())
                    .and_then(|src| schema::load(Box::leak(src.into_boxed_str())));
                for &i in list {
                    let r = match &schema {
                        Err(e) => format!("ERROR {e}"),
                        Ok(schema) => {
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                plan_text(schema, rows[i][2])
                            }))
                            .unwrap_or_else(|e| {
                                let m = e
                                    .downcast_ref::<&str>()
                                    .map(|s| s.to_string())
                                    .or_else(|| e.downcast_ref::<String>().cloned())
                                    .unwrap_or_default();
                                format!("PANIC {m}")
                            })
                        }
                    };
                    results[i].set(r).unwrap();
                }
            });
        }
    });
    let mut text = String::new();
    for ([name, ..], r) in rows.iter().zip(results) {
        text.push_str("=== ");
        text.push_str(name);
        text.push('\n');
        text.push_str(&r.into_inner().unwrap());
        if !text.ends_with('\n') {
            text.push('\n');
        }
    }
    std::fs::write(out, text).unwrap_or_else(|e| die(&format!("{out}: {e}")));
}

fn plan_text(schema: &schema::Schema, src: &str) -> String {
    let op = match op::parse(src, schema) {
        Ok(op) => op,
        Err(e) => return format!("ERROR {e}"),
    };
    let p = plan::plan_with(schema, &op, reuse());
    if !p.spots.is_empty() {
        return format!("ERROR {}", print::summary(&p).replace('\n', ";"));
    }
    let reqs = print::requests(&p);
    print::render(&p, &reqs, false)
}

/// parse + plan of one operation: time, peak heap, allocations and bytes.
fn bench_once(
    schema: &schema::Schema,
    src: &str,
) -> Result<(Duration, usize, usize, usize), String> {
    let base = LIVE.load(Relaxed);
    PEAK.store(base, Relaxed);
    let (c0, b0) = (COUNT.load(Relaxed), BYTES.load(Relaxed));
    let t = Instant::now();
    let op = op::parse(src, schema)?;
    let p = plan::plan_with(schema, &op, reuse());
    let d = t.elapsed();
    let out = (
        d,
        PEAK.load(Relaxed) - base,
        COUNT.load(Relaxed) - c0,
        BYTES.load(Relaxed) - b0,
    );
    if !p.spots.is_empty() {
        return Err(print::summary(&p).replace('\n', ";"));
    }
    std::hint::black_box(&p);
    Ok(out)
}

/// Per case (`name \t supergraph \t operation`): best and median of runs
/// for 2s (10 to 1000), and the heap of a warm run. One thread; the
/// supergraph's load isn't counted.
fn bench_set(cases: &str, out: &str) {
    let mut text =
        String::from("case\titers\tmin_ns\tmedian_ns\tpeak_bytes\tallocs\talloc_bytes\n");
    for line in read(cases).lines() {
        let [name, sg, op]: [&str; 3] = line
            .splitn(3, '\t')
            .collect::<Vec<_>>()
            .try_into()
            .unwrap_or_else(|_| die("bad case line"));
        if std::env::var("PLAN_LOAD").is_ok() {
            // supergraph load median and the heap the schema keeps
            let sdl = read(sg);
            let mut l = Vec::new();
            let mut kept = 0;
            for _ in 0..5 {
                let base = LIVE.load(Relaxed);
                let t = Instant::now();
                let s = schema::load(sdl).unwrap_or_else(|e| die(&e));
                l.push(t.elapsed().as_nanos());
                kept = LIVE.load(Relaxed) - base;
                drop(s);
            }
            l.sort();
            text.push_str(&format!("{name}\t{}\t{kept}\n", l[2]));
            continue;
        }
        let schema = schema::load(read(sg)).unwrap_or_else(|e| die(&e));
        let src = read(op);
        if std::env::var("PLAN_STAGES").is_ok() {
            // medians of parse alone and plan alone
            let med = |mut v: Vec<u128>| {
                v.sort();
                v[v.len() / 2]
            };
            let (mut a, mut b) = (Vec::new(), Vec::new());
            let start = Instant::now();
            while a.len() < 10 || (start.elapsed() < Duration::from_secs(2) && a.len() < 1000) {
                let t = Instant::now();
                let o = op::parse(src, &schema).unwrap_or_else(|e| die(&e));
                a.push(t.elapsed().as_nanos());
                let t = Instant::now();
                std::hint::black_box(plan::plan(&schema, &o));
                b.push(t.elapsed().as_nanos());
            }
            text.push_str(&format!("{name}\t{}\t{}\n", med(a), med(b)));
            continue;
        }
        let mut warm = match bench_once(&schema, src) {
            Ok(r) => r,
            Err(e) => {
                text.push_str(&format!("{name}\tERROR {e}\n"));
                continue;
            }
        };
        for _ in 0..3 {
            warm = bench_once(&schema, src).unwrap();
        }
        let mut times = Vec::new();
        let start = Instant::now();
        while times.len() < 10 || (start.elapsed() < Duration::from_secs(2) && times.len() < 1000) {
            times.push(bench_once(&schema, src).unwrap().0);
        }
        times.sort();
        let (_, peak, allocs, bytes) = warm;
        text.push_str(&format!(
            "{name}\t{}\t{}\t{}\t{peak}\t{allocs}\t{bytes}\n",
            times.len(),
            times[0].as_nanos(),
            times[times.len() / 2].as_nanos()
        ));
    }
    std::fs::write(out, text).unwrap_or_else(|e| die(&format!("{out}: {e}")));
}

/// `--reuse`: plan for a router with entity reuse on
fn reuse() -> bool {
    std::env::args().any(|a| a == "--reuse")
}
