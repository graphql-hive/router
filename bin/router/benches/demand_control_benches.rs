use criterion::Criterion;
use criterion::{criterion_group, criterion_main};
use hive_router::executor::execution::demand_control::{
    compile_actual_subgraph_cost_plan, estimate_actual_subgraph_response_cost_with_compiled_plan,
};
use hive_router::executor::response::value::Value;
use hive_router::query_planner::ast::{document::Document, normalization::normalize_operation};
use hive_router::query_planner::state::supergraph_state::SupergraphState;
use hive_router::query_planner::utils::parsing::{parse_operation, parse_schema};
use std::hint::black_box;

fn build_subgraph_operation(
    supergraph_sdl: &str,
    operation_str: &str,
) -> (SupergraphState, Document) {
    let schema = parse_schema(supergraph_sdl);
    let supergraph_state = SupergraphState::new(&schema);
    let normalized =
        normalize_operation(&supergraph_state, &parse_operation(operation_str), None).unwrap();
    let document = Document {
        operation: normalized.operation,
        fragments: vec![],
    };
    (supergraph_state, document)
}

fn demand_control_benchmarks(c: &mut Criterion) {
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
        &nested_operation,
        &nested_supergraph_state,
        &Default::default(),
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
    let nested_variable_values = Some(std::collections::HashMap::from([(
        "includeDetails".to_string(),
        sonic_rs::json!(true),
    )]));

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
        &entities_operation,
        &entities_supergraph_state,
        &Default::default(),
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
                black_box(&None::<std::collections::HashMap<String, sonic_rs::Value>>),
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
    );
    let batch_supergraph_state = SupergraphState::new(&schema);
    let normalized = normalize_operation(
        &batch_supergraph_state,
        &parse_operation(batch_op_str),
        None,
    )
    .unwrap();
    let batch_operation = Document {
        operation: normalized.operation,
        fragments: vec![],
    };
    let batch_compiled_plan = compile_actual_subgraph_cost_plan(
        &batch_operation,
        &batch_supergraph_state,
        &Default::default(),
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
                black_box(&None::<std::collections::HashMap<String, sonic_rs::Value>>),
                black_box(&batch_supergraph_state),
            ))
        });
    });
}

/// Compiling and evaluating the estimated cost of a planned operation
fn estimated_cost_benchmarks(c: &mut Criterion) {
    use hive_router::config::demand_control::DemandControlConfig;
    use hive_router::executor::execution::plan::CoerceVariablesPayload;
    use hive_router::pipeline::demand_control::formula::evaluate_formula_plan;
    use hive_router::pipeline::demand_control::runtime::DemandControlRuntime;
    use hive_router::query_planner::graph::PlannerOverrideContext;
    use hive_router::query_planner::planner::Planner;
    use hive_router::query_planner::utils::cancellation::CancellationToken;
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
            "../../bench/supergraph.graphql",
            "../../bench/operation.graphql",
        ),
        (
            "abstract_fragments",
            "../../e2e/fixtures/demand_control/basic_supergraph_schema.graphql",
            "../../e2e/fixtures/demand_control/basic_fragments_query.graphql",
        ),
        (
            "custom_costs",
            "../../e2e/fixtures/demand_control/custom_cost_schema.graphql",
            "../../e2e/fixtures/demand_control/custom_cost_query.graphql",
        ),
    ];

    for (name, supergraph_path, operation_path) in cases {
        let sdl = std::fs::read_to_string(supergraph_path).unwrap();
        let planner =
            Planner::new_from_supergraph(&parse_schema(&sdl), Default::default()).unwrap();
        let supergraph_state = planner.supergraph();
        let operation_text = std::fs::read_to_string(operation_path).unwrap();
        let operation =
            normalize_operation(supergraph_state, &parse_operation(&operation_text), None)
                .unwrap()
                .operation;
        let query_plan = planner
            .plan_from_normalized_operation(
                &operation,
                PlannerOverrideContext::default(),
                &CancellationToken::new(),
            )
            .unwrap();
        let variables = CoerceVariablesPayload {
            variables_map: None,
        };

        for (abstract_types, runtime) in &runtimes {
            c.bench_function(
                &format!("demand_control/estimated/{abstract_types}/{name}/compile"),
                |b| {
                    b.iter(|| {
                        black_box(runtime.compile_plan(
                            black_box(&query_plan),
                            black_box(&operation),
                            "Query",
                            black_box(supergraph_state),
                        ))
                    });
                },
            );

            let formula_plan =
                runtime.compile_plan(&query_plan, &operation, "Query", supergraph_state);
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
