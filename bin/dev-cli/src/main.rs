use std::env;
use std::process;

use hive_router::executor::introspection::schema::SchemaWithMetadata;
use hive_router::executor::projection::plan::ProjectionPlan;
use hive_router::query_planner::ast::normalization::normalize_operation;
use hive_router::query_planner::consumer_schema::ConsumerSchema;
use hive_router::query_planner::fast::FastSchema;
use hive_router::query_planner::state::supergraph_state::SupergraphState;
use hive_router::query_planner::utils::parsing::parse_operation;
use hive_router::query_planner::utils::parsing::parse_schema;

fn main() {
    let args: Vec<String> = env::args().collect();

    if args.len() < 3 {
        eprintln!("Usage: query-planner <command> <supergraph_path> [...]");
        process::exit(1);
    }

    let read = |path: &str| std::fs::read_to_string(path).expect("Unable to read input file");
    match args[1].as_str() {
        "consumer_schema" => {
            let consumer_schema =
                ConsumerSchema::new_from_supergraph(&parse_schema(&read(&args[2])), false);
            println!("{}", consumer_schema.document);
        }
        "plan" => {
            let supergraph_sdl = read(&args[2]);
            let query = read(&args[3]);
            let fast =
                FastSchema::new(supergraph_sdl.clone()).expect("failed to load the supergraph");
            if args.contains(&"--json".into()) {
                // the router's plan format, for what it covers so far
                let supergraph = SupergraphState::new(&parse_schema(&supergraph_sdl));
                let Some(plan) = fast.plan(&query, &supergraph, 0) else {
                    eprintln!("not covered by the router's plan format yet");
                    process::exit(1);
                };
                println!("{}", serde_json::to_string_pretty(&plan).unwrap());
            } else {
                println!("{}", fast.render(&query, 0).expect("failed to plan"));
            }
        }
        "normalize" => {
            let supergraph = SupergraphState::new(&parse_schema(&read(&args[2])));
            let document =
                normalize_operation(&supergraph, &parse_operation(&read(&args[3])), None).unwrap();
            println!("{}", document.executable_operation());
        }
        "projection" => {
            let parsed_schema = parse_schema(&read(&args[2]));
            let supergraph = SupergraphState::new(&parsed_schema);
            let document =
                normalize_operation(&supergraph, &parse_operation(&read(&args[3])), None).unwrap();
            let schema_metadata =
                ConsumerSchema::new_from_supergraph(&parsed_schema, false).schema_metadata();
            let (_, projection) =
                ProjectionPlan::from_operation(document.executable_operation(), &schema_metadata);
            println!("{projection}");
        }
        _ => {
            eprintln!(
                "Unknown command. Available commands: consumer_schema, plan, normalize, projection"
            );
            process::exit(1);
        }
    };
}
