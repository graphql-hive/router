use criterion::Criterion;
use criterion::{criterion_group, criterion_main};
use hive_router::executor::execution::demand_control::{
    compile_actual_subgraph_cost_plan, estimate_actual_subgraph_response_cost_with_compiled_plan,
};
use hive_router::executor::program::Var;
use hive_router::executor::response::value::Value;
use hive_router::executor::variables::CoercedVariables;
use hive_router::query_planner::planner::doc;
use hive_router::query_planner::state::supergraph_state::SupergraphState;
use hive_router::sdl::parse as parse_schema;
use std::hint::black_box;

fn build_subgraph_operation<'s>(
    supergraph_sdl: &'s str,
    operation_str: &str,
) -> (SupergraphState<'s>, String) {
    let schema = parse_schema(supergraph_sdl).unwrap();
    (SupergraphState::new(&schema), operation_str.to_string())
}

fn demand_control_benchmarks(c: &mut Criterion) {
    let declared = [Var::new("includeDetails")];
    // --- Nested lists with conditional field ---
    let (nested_supergraph_state, nested_operation) = build_subgraph_operation(
        r#"
        type Query {
            products: [Product!]!
        }
        type Product {
            id: ID!
            details: Details
        }
        type Details {
            sku: String
        }
        "#,
        r#"
        query($includeDetails: Boolean!) {
            products {
                id
                details @include(if: $includeDetails) {
                    sku
                }
            }
        }
        "#,
    );
    let nested_compiled_plan = compile_actual_subgraph_cost_plan(
        &doc::parse(&nested_operation).unwrap(),
        "Query",
        &nested_supergraph_state,
        declared.as_slice().into(),
        Default::default(),
    );
    let nested_response: Value<'static> = sonic_rs::from_str(
        r#"{
            "products": [
                { "id": "p1", "details": { "sku": "sku-1" } },
                { "id": "p2", "details": null },
                { "id": "p3", "details": { "sku": "sku-3" } }
            ]
        }"#,
    )
    .unwrap();
    let nested_variable_values = CoercedVariables::unchecked(r#"{"includeDetails":true}"#);

    c.bench_function("demand_control/nested_lists/compiled", |b| {
        b.iter(|| {
            black_box(estimate_actual_subgraph_response_cost_with_compiled_plan(
                black_box(&nested_compiled_plan),
                black_box(&nested_response),
                black_box(&nested_variable_values),
                black_box(&nested_supergraph_state),
            ))
        });
    });

    // --- Single _entities (FlattenFetch) ---
    let (entities_supergraph_state, entities_operation) = build_subgraph_operation(
        r#"
        scalar _Any
        union _Entity = Book | Author
        type Query {
            _entities(representations: [_Any!]!): [_Entity]!
        }
        type Book { title: String }
        type Author { name: String }
        "#,
        r#"
        query($representations: [_Any!]!) {
            _entities(representations: $representations) {
                __typename
                ... on Book { title }
                ... on Author { name }
            }
        }
        "#,
    );
    let entities_compiled_plan = compile_actual_subgraph_cost_plan(
        &doc::parse(&entities_operation).unwrap(),
        "Query",
        &entities_supergraph_state,
        declared.as_slice().into(),
        Default::default(),
    );
    let entities_response: Value<'static> = sonic_rs::from_str(
        r#"{
            "_entities": [
                { "__typename": "Book", "title": "Book A" },
                { "__typename": "Author", "name": "Author B" },
                { "__typename": "Book", "title": "Book C" }
            ]
        }"#,
    )
    .unwrap();

    c.bench_function("demand_control/entities_flatten_fetch/compiled", |b| {
        b.iter(|| {
            black_box(estimate_actual_subgraph_response_cost_with_compiled_plan(
                black_box(&entities_compiled_plan),
                black_box(&entities_response),
                black_box(&CoercedVariables::default()),
                black_box(&entities_supergraph_state),
            ))
        });
    });

    // --- Aliased _entities groups (BatchFetch) ---
    let batch_op_str = r#"
        query($r0:[_Any!]!,$r1:[_Any!]!){
            _e0:_entities(representations:$r0){
                __typename
                ... on Book { title }
            }
            _e1:_entities(representations:$r1){
                __typename
                ... on Author { name }
            }
        }
    "#;
    let schema = parse_schema(
        r#"
        scalar _Any
        union _Entity = Book | Author
        type Query {
            _entities(representations: [_Any!]!): [_Entity]!
        }
        type Book { title: String }
        type Author { name: String }
        "#,
    )
    .unwrap();
    let batch_supergraph_state = SupergraphState::new(&schema);
    let batch_operation = batch_op_str.to_string();
    let batch_compiled_plan = compile_actual_subgraph_cost_plan(
        &doc::parse(&batch_operation).unwrap(),
        "Query",
        &batch_supergraph_state,
        declared.as_slice().into(),
        Default::default(),
    );
    let batch_response: Value<'static> = sonic_rs::from_str(
        r#"{
            "_e0": [
                { "__typename": "Book", "title": "Book A" },
                { "__typename": "Book", "title": "Book B" }
            ],
            "_e1": [
                { "__typename": "Author", "name": "Author X" }
            ]
        }"#,
    )
    .unwrap();

    c.bench_function("demand_control/entities_batch_fetch/compiled", |b| {
        b.iter(|| {
            black_box(estimate_actual_subgraph_response_cost_with_compiled_plan(
                black_box(&batch_compiled_plan),
                black_box(&batch_response),
                black_box(&CoercedVariables::default()),
                black_box(&batch_supergraph_state),
            ))
        });
    });
}

/// Compiling and evaluating the estimated cost of a planned operation
fn estimated_cost_benchmarks(c: &mut Criterion) {
    use hive_router::config::demand_control::DemandControlConfig;
    use hive_router::pipeline::demand_control::formula::evaluate_formula_plan;
    use hive_router::pipeline::demand_control::runtime::DemandControlRuntime;
    use hive_router::query_planner::planner::doc::Parsed;
    use hive_router::query_planner::{PlannerSchemas, PlanningInput};
    use hive_router::telemetry::metrics::Metrics;
    use std::sync::Arc;

    let runtimes = ["sum", "max"].map(|abstract_types| {
        let config: DemandControlConfig = serde_json::from_str(&format!(
            r#"{{
                "enabled": true,
                "operation_cost": {{ "max": 1000000, "mode": "measure" }},
                "subgraphs_budget": {{ "mode": "measure" }},
                "default_list_size": {{ "all": 10 }},
                "abstract_types": "{abstract_types}"
            }}"#
        ))
        .unwrap();
        let runtime =
            DemandControlRuntime::from_config(Some(&config), Arc::new(Metrics::new(None))).unwrap();
        (abstract_types, runtime)
    });

    let cases = [
        (
            "bench_operation",
            include_str!("../../../bench/supergraph.graphql"),
            include_str!("../../../bench/operation.graphql"),
        ),
        (
            "abstract_fragments",
            include_str!("../../../e2e/fixtures/demand_control/radio_schema.graphql"),
            include_str!("../../../e2e/fixtures/demand_control/radio_highlights.graphql"),
        ),
        (
            "custom_costs",
            include_str!("../../../e2e/fixtures/demand_control/print_shop_schema.graphql"),
            include_str!("../../../e2e/fixtures/demand_control/print_preview.graphql"),
        ),
    ];

    for (name, sdl, operation_text) in cases {
        let supergraph_state = &SupergraphState::new(&parse_schema(sdl).unwrap());
        let parsed = Parsed::new(operation_text.to_string().into()).unwrap();
        let input = PlanningInput {
            parsed: &parsed,
            name: None,
            labels: 0,
            rejected: &[],
            reuse: false,
            defer: false,
        };
        let program = PlannerSchemas::new(sdl)
            .unwrap()
            .program(&input, None, |_| usize::MAX, None)
            .unwrap();
        let variables = CoercedVariables::default();
        let compile = |runtime: &DemandControlRuntime| {
            runtime.compile_program(&program, parsed.doc(), None, "Query", supergraph_state)
        };

        for (abstract_types, runtime) in &runtimes {
            c.bench_function(
                &format!("demand_control/estimated/{abstract_types}/{name}/compile"),
                |b| {
                    b.iter(|| black_box(compile(black_box(runtime))));
                },
            );

            let formula_plan = compile(runtime);
            c.bench_function(
                &format!("demand_control/estimated/{abstract_types}/{name}/evaluate"),
                |b| {
                    b.iter(|| {
                        black_box(evaluate_formula_plan(
                            black_box(&formula_plan),
                            black_box(supergraph_state),
                            black_box(&variables),
                        ))
                    });
                },
            );
        }
    }
}

criterion_group!(
    benches,
    demand_control_benchmarks,
    estimated_cost_benchmarks
);
criterion_main!(benches);
