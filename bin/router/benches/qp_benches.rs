use criterion::{criterion_group, criterion_main, measurement::WallTime, Bencher, Criterion};
use hive_router::query_planner::state::supergraph_state::SupergraphState;
use hive_router::query_planner::PlannerSchemas;
use std::hint::black_box;
use std::time::Duration;

/// The planner and the supergraph it plans over
struct Planner {
    schemas: PlannerSchemas<'static>,
    supergraph: SupergraphState<'static>,
}

impl Planner {
    fn new(schema_path: &str) -> Self {
        // kept for the whole run
        let sdl = std::fs::read_to_string(schema_path)
            .expect("Unable to read supergraph")
            .leak();
        Self {
            supergraph: SupergraphState::new(&hive_router::sdl::parse(sdl).unwrap()),
            schemas: PlannerSchemas::new(sdl).expect("failed to create planner"),
        }
    }
}

fn bench_query_plan(c: &mut Criterion, name: &str, planner: &Planner, query: &str) {
    let mut benchmark = |b: &mut Bencher<'_, WallTime>| {
        b.iter(|| {
            let query_plan = black_box(&planner.schemas)
                .plan(black_box(query), &planner.supergraph, 0)
                .unwrap();
            black_box(query_plan);
        })
    };

    if matches!(
        name,
        "query_plan_wfg_mutation_1" | "query_plan_wfg_query_1" | "query_plan_wfg_query_2"
    ) {
        let mut group = c.benchmark_group(name);
        group.sample_size(10);
        group.measurement_time(Duration::from_secs(5));
        group.bench_function("plan", &mut benchmark);
        group.finish();
    } else {
        c.bench_function(name, &mut benchmark);
    }
}

fn query_plan_pipeline(c: &mut Criterion) {
    let planner = Planner::new("../../bench/supergraph.graphql");

    let query = std::fs::read_to_string("../../bench/operation.graphql").unwrap();
    bench_query_plan(c, "query_plan", &planner, &query);

    bench_fixture_plans(
        c,
        &[
            (
                "query_plan_grafbase_many_plans",
                "./fixture/grafbase-many-plans/supergraph.graphql",
                "./fixture/grafbase-many-plans/operation.graphql",
            ),
            (
                "query_plan_bfg_operation_1",
                "./fixture/bfg/supergraph.graphql",
                "./fixture/bfg/operation-1.graphql",
            ),
            (
                "query_plan_bfg_operation_2",
                "./fixture/bfg/supergraph.graphql",
                "./fixture/bfg/operation-2.graphql",
            ),
            (
                "query_plan_wfg_mutation_1",
                "./fixture/wfg/supergraph.graphql",
                "./fixture/wfg/mutation-1.graphql",
            ),
            (
                "query_plan_wfg_query_1",
                "./fixture/wfg/supergraph.graphql",
                "./fixture/wfg/query-1.graphql",
            ),
            (
                "query_plan_wfg_query_2",
                "./fixture/wfg/supergraph.graphql",
                "./fixture/wfg/query-2.graphql",
            ),
        ],
    );
}

fn cache_preparation(c: &mut Criterion) {
    let mut group = c.benchmark_group("cache_preparation");
    for (name, schema_path, operation_path) in [
        (
            "bench",
            "../../bench/supergraph.graphql",
            "../../bench/operation.graphql",
        ),
        (
            "many_plans",
            "./fixture/grafbase-many-plans/supergraph.graphql",
            "./fixture/grafbase-many-plans/operation.graphql",
        ),
    ] {
        let planner = Planner::new(schema_path);
        let query = std::fs::read_to_string(operation_path).unwrap();
        let plan = planner
            .schemas
            .plan(&query, &planner.supergraph, 0)
            .unwrap();
        // Planning and cloning are setup. Only consuming the plan is measured.
        group.bench_function(name, |b| {
            b.iter_batched(
                || plan.clone(),
                |plan| black_box(plan.into_executable()),
                criterion::BatchSize::SmallInput,
            )
        });
    }
    group.finish();
}

/// `@provides` under one union member, with fields from both members and a `@requires` that
/// reads the provided field.
fn provides_planning(c: &mut Criterion) {
    let planner = Planner::new("./fixture/tests/provides-union-member.supergraph.graphql");
    bench_query_plan(
        c,
        "query_plan_provides_union",
        &planner,
        "{ user { orders { label item { ... on Book { isbn stock } ... on Movie { title } } } } }",
    );
}

/// Plans one operation per fixture, each bench named after the fixture
fn bench_fixture_plans(c: &mut Criterion, fixtures: &[(&str, &str, &str)]) {
    for &(benchmark_name, schema_path, operation_path) in fixtures {
        let planner = Planner::new(schema_path);
        let query = std::fs::read_to_string(operation_path).expect("Unable to read operation");
        bench_query_plan(c, benchmark_name, &planner, &query);
    }
}

/// A single plan takes 0.5s or more here, so these run in their own group with 10 samples
/// instead of 100. Same bench names as before, unlike a benchmark_group.
fn slow_query_plans(c: &mut Criterion) {
    bench_fixture_plans(
        c,
        &[
            (
                "query_plan_abstract_many_subgraphs",
                "./fixture/abstract-many-subgraphs/supergraph.graphql",
                "./fixture/abstract-many-subgraphs/operation.graphql",
            ),
            (
                "query_plan_heavy_query",
                "./fixture/heavy-query/supergraph.graphql",
                "./fixture/heavy-query/operation.graphql",
            ),
        ],
    );
}

/// What a request runs past planning: printing the subgraph requests, and the whole program
/// path (parse, plan, print, build), which is what the router caches. Planning benches above
/// don't time either.
fn request_path(c: &mut Criterion) {
    use hive_router::query_planner::planner::{doc::Parsed, op, plan, print, schema};
    use hive_router::query_planner::PlanningInput;

    let mut group = c.benchmark_group("request_path");
    for (name, schema_path, operation_path) in [
        (
            "bench",
            "../../bench/supergraph.graphql",
            "../../bench/operation.graphql",
        ),
        (
            "many_plans",
            "./fixture/grafbase-many-plans/supergraph.graphql",
            "./fixture/grafbase-many-plans/operation.graphql",
        ),
        (
            "bfg_operation_1",
            "./fixture/bfg/supergraph.graphql",
            "./fixture/bfg/operation-1.graphql",
        ),
    ] {
        // kept for the whole run
        let sdl: &'static str = std::fs::read_to_string(schema_path)
            .expect("Unable to read supergraph")
            .leak();
        let query = std::fs::read_to_string(operation_path).unwrap();
        let s = schema::load(sdl).unwrap();
        let o = op::parse(&query, &s).unwrap();
        let p = plan::plan(&s, &o);
        group.bench_function(format!("{name}/print"), |b| {
            b.iter(|| black_box(print::requests(black_box(&p))))
        });
        let planner = PlannerSchemas::new(sdl).expect("failed to create planner");
        group.bench_function(format!("{name}/program"), |b| {
            b.iter(|| {
                let parsed = Parsed::new(query.as_str().into()).unwrap();
                let input = PlanningInput {
                    parsed: &parsed,
                    name: None,
                    labels: 0,
                    rejected: &[],
                    reuse: false,
                    defer: false,
                };
                black_box(planner.program(&input, None, |_| usize::MAX, None).unwrap())
            })
        });
    }
    group.finish();
}

fn all_benchmarks(c: &mut Criterion) {
    let _ = tracing::subscriber::set_global_default(tracing::subscriber::NoSubscriber::default());

    query_plan_pipeline(c);
    cache_preparation(c);
    provides_planning(c);
    request_path(c);
}

criterion_group!(benches, all_benchmarks);
criterion_group! {
    name = slow_benches;
    config = Criterion::default().sample_size(10);
    targets = slow_query_plans
}
criterion_main!(benches, slow_benches);
