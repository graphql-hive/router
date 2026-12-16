// local only: where supergraph load time goes
use std::time::Instant;

use hive_router::executor::introspection::schema::SchemaWithMetadata;
use hive_router::query_planner::consumer_schema::ConsumerSchema;
use hive_router::query_planner::fast::FastSchema;
use hive_router::query_planner::state::supergraph_state::SupergraphState;
fn parse_schema(sdl: &str) -> graphql_tools::static_graphql::schema::Document {
    graphql_tools::parser::parse_schema(sdl)
        .unwrap()
        .into_static()
}

fn t<R>(label: &str, f: impl FnOnce() -> R) -> R {
    let s = Instant::now();
    let r = f();
    println!("  {label:<28} {:>8.1} ms", s.elapsed().as_secs_f64() * 1e3);
    r
}

fn main() {
    for path in std::env::args().skip(1) {
        println!("{path}");
        let raw = std::fs::read_to_string(&path).unwrap();
        let doc = t("graphql-tools parse", || parse_schema(&raw));
        let text = t("print supergraph", || doc.to_string());
        let sdl = t("sdl::parse supergraph", || {
            hive_router::sdl::parse(&text).unwrap()
        });
        let _state = t("SupergraphState::new", || SupergraphState::new(&sdl));
        let cs = t("ConsumerSchema (both docs)", || {
            ConsumerSchema::new(&text, false).unwrap()
        });
        let _md = t("schema_metadata", || cs.schema_metadata());
        let _fv = t("validation Schema::new", || {
            hive_router::pipeline::validation::fast::Schema::new(cs.sdl())
        });
        let _fp = t("FastSchema::new", || FastSchema::new(&text).unwrap());
        let _pub = t("public sdl print", || cs.sdl().to_string());
    }
}
