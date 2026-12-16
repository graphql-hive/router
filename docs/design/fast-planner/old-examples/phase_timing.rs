// throwaway: CPU of each phase of a cold request (every cache missed), the way the pipeline runs
// them with default config and no plugins. Best of N each.
//   cargo run --profile bench-fast -p hive-router --example phase_timing -- <sdl> <query>...
use std::time::{Duration, Instant};

use graphql_tools::parser::minify_query;
use hive_router::executor::plugins::hooks::on_supergraph_load::{Supergraph, SupergraphOptions};
use hive_router::pipeline::validation::fast as fv;
use hive_router::query_planner::fast::client_document;

fn best<T>(n: usize, mut f: impl FnMut() -> T) -> Duration {
    (0..n)
        .map(|_| {
            let t = Instant::now();
            let v = std::hint::black_box(f());
            let e = t.elapsed();
            drop(v);
            e
        })
        .min()
        .unwrap()
}

fn us(d: Duration) -> String {
    format!("{:>9.1}", d.as_secs_f64() * 1e6)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let n: usize = std::env::var("ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(50);
    let sdl = std::fs::read_to_string(&args[0]).unwrap();
    let mut sg_options = SupergraphOptions::default();
    // what the router config gives
    sg_options.query_planner.entity_reuse = true;
    let sg = Supergraph::from_sdl("x", &sdl, sg_options).unwrap();
    let state = &sg.schemas().supergraph_state;
    let fast = &sg.schemas().fast_planner;
    let schema = &sg.schemas().fast_validation;
    let qp = &sg.options.query_planner;
    let options = fv::Options::default();

    println!(
        "{:<28} {:>9} {:>9} {:>9} {:>9} {:>9} {:>9} {:>9} {:>9} | {:>9} {:>9}",
        "µs",
        "parse",
        "to_gt",
        "parse_id",
        "v_parse",
        "validate",
        "skip_norm",
        "chk_plan",
        "program",
        "TOTAL",
        "(qp_op)"
    );
    for path in &args[1..] {
        let query = std::fs::read_to_string(path).unwrap();
        let q = query.as_str();

        // parse stage: planner-lexer parse, converted to graphql-tools, then minify + hive hash
        let parse = best(n, || fv::parse(q).unwrap());
        let doc = fv::parse(q).unwrap();
        let to_gt = best(n, || fv::to_graphql_tools(&doc));
        let gt = fv::to_graphql_tools(&doc);
        let parse_id = best(n, || {
            let m = minify_query(q).unwrap();
            let h = hive_console_sdk::agent::utils::normalize_operation(&doc);
            (m, md5::compute(h))
        });
        // validation stage: its own parse, then the rules
        // since the merge: validation reads the parse stage's document
        let v_parse = Duration::ZERO;
        let parsed = hive_router::query_planner::planner::doc::Parsed::new(q.into()).unwrap();
        let validate = best(n, || fv::validate(schema, &doc, &options));
        // normalization stage, the shortcut: router AST + projection plan + a check plan
        // since the drop: the client's operation in the router AST, no projection, no check plan
        let skip_norm = best(n, || client_document(&gt).unwrap());
        let chk_plan = Duration::ZERO;
        // plan stage: the planner's own parse + plan + print + program build
        let program = best(n, || {
            fast.program(
                q,
                None,
                None,
                qp.entity_reuse,
                0,
                |s| qp.max_aliases_per_request(s),
                None,
                &[],
                false,
                Some(&parsed),
            )
            .ok()
            .unwrap()
        });
        let qp_op = best(n, || {
            hive_router::query_planner::planner::op::from_doc(parsed.doc(), fast.schema(), None)
                .unwrap()
        });
        let total = parse + to_gt + parse_id + v_parse + validate + skip_norm + chk_plan + program;
        let name = path.rsplit('/').take(2).collect::<Vec<_>>();
        println!(
            "{:<28} {} {} {} {} {} {} {} {} | {} {}",
            format!("{}/{}", name[1], name[0]),
            us(parse),
            us(to_gt),
            us(parse_id),
            us(v_parse),
            us(validate),
            us(skip_norm),
            us(chk_plan),
            us(program),
            us(total),
            us(qp_op)
        );
        if std::env::var("STANDALONE").is_ok() {
            let t = best(n, || {
                hive_router::query_planner::planner::op::parse(q, fast.schema()).unwrap()
            });
            println!("  op::parse from text {}", us(t));
        }
        if std::env::var("SPLIT").is_ok() {
            let cd = best(n, || client_document(&gt).unwrap());
            let d = client_document(&gt).unwrap();
            // the projection plan is gone from the router
            let _ = &d;
            let pp = Duration::ZERO;
            let mn = best(n, || minify_query(q).unwrap());
            let hn = best(n, || {
                hive_console_sdk::agent::utils::normalize_operation(&doc)
            });
            let fp = best(n, || fast.plan(q, state, 0));
            println!(
                "  client_document {} projection {} | minify {} hive_normalize {} | check plan {}",
                us(cd),
                us(pp),
                us(mn),
                us(hn),
                us(fp)
            );
        }
    }
}
