use std::env;
use std::process;

use hive_router::executor::introspection::schema::SchemaWithMetadata;
use hive_router::executor::projection::plan::ProjectionPlan;
use hive_router::query_planner::ast::normalization::normalize_operation;
use hive_router::query_planner::ast::operation::OperationDefinition;
use hive_router::query_planner::connectors::{
    expand::{expand, SupergraphDocument},
    ConnectorDefinitions,
};
use hive_router::query_planner::consumer_schema::ConsumerSchema;
use hive_router::query_planner::graph::Graph;
use hive_router::query_planner::graph::PlannerOverrideContext;
use hive_router::query_planner::planner::best::find_best_combination;
use hive_router::query_planner::planner::fetch::fetch_graph::build_fetch_graph_from_query_tree;
use hive_router::query_planner::planner::fetch::fetch_graph::FetchGraph;
use hive_router::query_planner::planner::plan_nodes::planning::QueryPlan;
use hive_router::query_planner::planner::tree::query_tree::QueryTree;
use hive_router::query_planner::planner::walker::walk_operation;
use hive_router::query_planner::planner::{Planner, QueryPlannerOptions};
use hive_router::query_planner::state::supergraph_state::SupergraphState;
use hive_router::query_planner::utils::cancellation::CancellationToken;
use hive_router::query_planner::utils::parsing::parse_operation;
use hive_router::query_planner::utils::parsing::parse_schema;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

fn main() {
    let tree_layer = tracing_tree::HierarchicalLayer::new(2)
        .with_writer(std::io::stdout)
        .with_bracketed_fields(true)
        .with_deferred_spans(false)
        .with_wraparound(25)
        .with_indent_lines(true)
        .with_timer(tracing_tree::time::Uptime::default())
        .with_thread_names(false)
        .with_thread_ids(false)
        .with_targets(false);

    tracing_subscriber::registry()
        .with(tree_layer)
        .with(EnvFilter::from_default_env())
        .init();

    let args: Vec<String> = env::args().collect();

    if args.len() < 3 {
        eprintln!("Usage: query-planner <command> <supergraph_path> [...]");
        process::exit(1);
    }

    match args[1].as_str() {
        "consumer_schema" => process_consumer_schema(&args[2]),
        "graph" => {
            let supergraph_sdl =
                std::fs::read_to_string(&args[2]).expect("Unable to read input file");
            let parsed_schema = parse_schema(&supergraph_sdl);
            let supergraph = prepare_supergraph_state(&parsed_schema);
            let graph =
                Graph::graph_from_supergraph_state(&supergraph).expect("failed to create graph");
            println!("{}", graph);
        }
        "paths" => {
            let (graph, operation, supergraph_state) = load_graph_operation(&args[2], &args[3]);
            let override_context = PlannerOverrideContext::default();
            let cancellation_token = CancellationToken::new();
            let best_paths_per_leaf = walk_operation(
                &graph,
                supergraph_state,
                &override_context,
                &operation,
                &cancellation_token,
                None,
            )
            .unwrap();

            for (index, best_path) in best_paths_per_leaf
                .root_field_groups
                .iter()
                .flatten()
                .enumerate()
            {
                println!(
                    "Path at index {} has total of {} best paths:",
                    index,
                    best_path.len(),
                );

                for path in best_path {
                    println!("    {}", path.pretty_print(&graph));
                }
            }

            // a mutation or subscription field more than one subgraph can run has an empty spot
            // above, the planner picks one of these
            for (root_field, choices) in &best_paths_per_leaf.entrypoint_choices {
                println!(
                    "Root field at index {} can start in {} subgraphs:",
                    root_field,
                    choices.len(),
                );
                for (choice, paths_per_leaf) in choices.iter().enumerate() {
                    println!("  Choice {}:", choice);
                    for (index, best_path) in paths_per_leaf.iter().enumerate() {
                        println!(
                            "    Path at index {} has total of {} best paths:",
                            index,
                            best_path.len(),
                        );
                        for path in best_path {
                            println!("        {}", path.pretty_print(&graph));
                        }
                    }
                }
            }
        }
        "fetch_graph" => {
            let fetch_graph = process_fetch_graph(&args[2], &args[3]);
            println!("{}", fetch_graph);
        }
        "plan" => {
            let plan = process_plan(&args[2], &args[3]);
            if args.contains(&"--json".into()) {
                println!("{}", serde_json::to_string_pretty(&plan).unwrap());
            } else {
                println!("{}", plan);
            }
        }
        "normalize" => {
            let supergraph_sdl =
                std::fs::read_to_string(&args[2]).expect("Unable to read input file");
            let parsed_schema = parse_schema(&supergraph_sdl);
            let supergraph = prepare_supergraph_state(&parsed_schema);
            let document_text =
                std::fs::read_to_string(&args[3]).expect("Unable to read input file");
            let parsed_document = parse_operation(&document_text);
            let document = normalize_operation(&supergraph, &parsed_document, None).unwrap();
            let operation = document.executable_operation();

            println!("{}", operation);
        }
        "projection" => {
            let supergraph_sdl =
                std::fs::read_to_string(&args[2]).expect("Unable to read input file");
            let parsed_schema = parse_schema(&supergraph_sdl);
            let supergraph = prepare_supergraph_state(&parsed_schema);
            let document_text =
                std::fs::read_to_string(&args[3]).expect("Unable to read input file");
            let parsed_document = parse_operation(&document_text);
            let document = normalize_operation(&supergraph, &parsed_document, None).unwrap();
            let operation = document.executable_operation();
            let consumer_schema = ConsumerSchema::new_from_supergraph(&parsed_schema, false);
            let schema_metadata = consumer_schema.schema_metadata();

            let (_, projection) = ProjectionPlan::from_operation(operation, &schema_metadata);
            println!("{projection}");
        }
        _ => {
            eprintln!("Unknown command. Available commands: consumer_schema, graph, paths, fetch_graph, plan");
            process::exit(1);
        }
    };
}

fn process_consumer_schema(path: &str) {
    let supergraph_sdl = std::fs::read_to_string(path).expect("Unable to read input file");
    let parsed_schema = parse_schema(&supergraph_sdl);
    let consumer_schema = ConsumerSchema::new_from_supergraph(&parsed_schema, false);

    println!("{}", consumer_schema.document);
}

fn process_fetch_graph(supergraph_path: &str, operation_path: &str) -> FetchGraph {
    let (graph, query_tree, supergraph_state, operation) =
        process_merged_tree(supergraph_path, operation_path);

    let override_context = PlannerOverrideContext::default();
    let cancellation_token = CancellationToken::new();
    build_fetch_graph_from_query_tree(
        &graph,
        supergraph_state,
        &override_context,
        query_tree,
        &operation,
        &QueryPlannerOptions::default(),
        &cancellation_token,
    )
    .expect("failed to build fetch graph")
}

fn process_plan(supergraph_path: &str, operation_path: &str) -> QueryPlan {
    let supergraph_sdl =
        std::fs::read_to_string(supergraph_path).expect("Unable to read input file");
    let planner = Planner::new_from_supergraph(
        &parse_schema(&supergraph_sdl),
        QueryPlannerOptions::default(),
    )
    .expect("failed to create planner");
    let operation = get_operation(operation_path, planner.supergraph());

    planner
        .plan_from_normalized_operation(
            &operation,
            &PlannerOverrideContext::default(),
            &CancellationToken::new(),
        )
        .expect("failed to build query plan")
}

fn process_merged_tree(
    supergraph_path: &str,
    operation_path: &str,
) -> (
    Graph<'static>,
    QueryTree,
    &'static SupergraphState,
    OperationDefinition,
) {
    let (graph, operation, supergraph_state) =
        load_graph_operation(supergraph_path, operation_path);
    let override_context = PlannerOverrideContext::default();
    let cancellation_token = CancellationToken::new();
    let best_paths_per_leaf = walk_operation(
        &graph,
        supergraph_state,
        &override_context,
        &operation,
        &cancellation_token,
        None,
    )
    .unwrap();
    let query_tree =
        find_best_combination(&graph, best_paths_per_leaf, &cancellation_token).unwrap();

    (graph, query_tree, supergraph_state, operation)
}

fn get_operation(operation_path: &str, supergraph: &SupergraphState) -> OperationDefinition {
    let document_text = std::fs::read_to_string(operation_path).expect("Unable to read input file");
    let parsed_document = parse_operation(&document_text);
    let document = normalize_operation(supergraph, &parsed_document, None).unwrap();
    let operation = document.executable_operation();

    operation.clone()
}

fn prepare_supergraph_state(parsed_schema: &SupergraphDocument) -> SupergraphState {
    let Some(connectors) =
        ConnectorDefinitions::from_supergraph(parsed_schema).expect("failed to load connectors")
    else {
        return SupergraphState::new(parsed_schema);
    };
    let (expanded, _) = expand(parsed_schema, &connectors).expect("failed to expand connectors");
    SupergraphState::new(&expanded)
}

fn load_graph_operation(
    supergraph_path: &str,
    operation_path: &str,
) -> (
    Graph<'static>,
    OperationDefinition,
    &'static SupergraphState,
) {
    let supergraph_sdl =
        std::fs::read_to_string(supergraph_path).expect("Unable to read input file");
    let parsed_schema = parse_schema(&supergraph_sdl);
    let supergraph = Box::leak(Box::new(prepare_supergraph_state(&parsed_schema)));
    let graph = Graph::graph_from_supergraph_state(supergraph).expect("failed to create graph");
    let operation = get_operation(operation_path, supergraph);

    (graph, operation, supergraph)
}
