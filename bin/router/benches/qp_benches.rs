use criterion::{criterion_group, criterion_main, measurement::WallTime, Bencher, Criterion};
use graphql_tools::parser::query::Document;
use hive_router::query_planner::ast::minification::minify_operation;
use hive_router::query_planner::ast::normalization::normalize_operation;
use hive_router::query_planner::ast::operation::OperationDefinition;
use hive_router::query_planner::fast::FastSchema;
use hive_router::query_planner::state::supergraph_state::SupergraphState;
use hive_router::query_planner::utils::parsing::{parse_operation, parse_schema};
use std::hint::black_box;
use std::time::Duration;

/// The planner and the supergraph it plans over
struct Planner {
    fast: FastSchema,
    supergraph: SupergraphState,
}

impl Planner {
    fn new(schema_path: &str) -> Self {
        let sdl = std::fs::read_to_string(schema_path).expect("Unable to read supergraph");
        Self {
            supergraph: SupergraphState::new(&parse_schema(&sdl)),
            fast: FastSchema::new(sdl).expect("failed to create planner"),
        }
    }
}

fn get_executable_operation(
    parsed_document: &Document<'static, String>,
    supergraph_state: &SupergraphState,
    operation_name: Option<&str>,
) -> OperationDefinition {
    normalize_operation(supergraph_state, parsed_document, operation_name)
        .unwrap()
        .operation
}

fn bench_query_plan(c: &mut Criterion, name: &str, planner: &Planner, query: &str) {
    let mut benchmark = |b: &mut Bencher<'_, WallTime>| {
        b.iter(|| {
            let query_plan = black_box(&planner.fast)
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
    let supergraph_state = &planner.supergraph;

    let query = std::fs::read_to_string("../../bench/operation.graphql").unwrap();
    let parsed_document = parse_operation(&query);
    let operation = get_executable_operation(&parsed_document, supergraph_state, Some("TestQuery"));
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

    c.bench_function("normalization", |b| {
        b.iter(|| {
            let op = get_executable_operation(
                black_box(&parsed_document),
                black_box(supergraph_state),
                black_box(Some("TestQuery")),
            );
            black_box(op);
        })
    });

    c.bench_function("minification", |b| {
        b.iter_batched(
            || operation.clone(),
            |cloned_operation| {
                let bb_supergraph_state = black_box(supergraph_state);
                let bb_operation = black_box(cloned_operation);
                let op = minify_operation(bb_operation, bb_supergraph_state, None).unwrap();
                black_box(op);
            },
            criterion::BatchSize::SmallInput,
        )
    });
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
        let plan = planner.fast.plan(&query, &planner.supergraph, 0).unwrap();
        // Planning and cloning are setup. Only consuming the plan is measured.
        group.bench_function(name, |b| {
            b.iter_batched(
                || plan.clone(),
                |plan| black_box(plan.into_executable(&planner.supergraph)),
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

fn all_benchmarks(c: &mut Criterion) {
    let _ = tracing::subscriber::set_global_default(tracing::subscriber::NoSubscriber::default());

    query_plan_pipeline(c);
    cache_preparation(c);
    provides_planning(c);
}

criterion_group!(benches, all_benchmarks);
criterion_group! {
    name = slow_benches;
    config = Criterion::default().sample_size(10);
    targets = slow_query_plans
}
criterion_main!(benches, slow_benches);
