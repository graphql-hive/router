use criterion::{criterion_group, criterion_main, Criterion};
use hive_router::{
    config::parse_yaml_config, init_rustls_crypto_provider,
    plugins::hooks::on_supergraph_load::Supergraph, ExecutionRequest, Router,
};
use serde_json::{json, Value};

fn connector_fetches(c: &mut Criterion) {
    init_rustls_crypto_provider();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let config = parse_yaml_config("supergraph: {source: plugin}".into()).unwrap();
    let router = runtime.block_on(Router::builder(config).build()).unwrap();

    // feed the root connector a payload through $args instead of running an http server
    let sdl = include_str!("../src/query_planner/tests/fixtures/connectors/inventory/supergraph.graphql")
        .replace("stock(filter: StockFilter)", "stock(items: JSON!)")
        .replace(
            r#"http: {GET: "https://stock.example.com", queryParams: "color: $args.filter.color"}, selection: "id color""#,
            r#"selection: "$args.items { id color }""#,
        )
        .replace("$(true)", "$this.id->size->gt(0)")
        + "\nscalar JSON @join__type(graph: REST)";
    let graph = Supergraph::from_sdl("stock", &sdl, Default::default()).unwrap();

    for (name, count, fields) in [
        ("connector/root", 1000, "id color"),
        ("connector/entities", 500, "id available"),
    ] {
        let items: Vec<_> = (0..count)
            .map(|id| {
                let mut item = json!({"id": id, "color": "GREEN"});
                if fields == "id color" {
                    for n in 0..18 {
                        item[format!("attribute{n}")] = json!("in stock");
                    }
                }
                item
            })
            .collect();
        let items: sonic_rs::Value =
            sonic_rs::from_slice(&serde_json::to_vec(&items).unwrap()).unwrap();
        let query = format!("query($items: JSON!) {{ stock(items: $items) {{ {fields} }} }}");
        let execute = || {
            router.execute(
                ExecutionRequest::new(&query)
                    .variable("items", items.clone())
                    .supergraph(&graph),
            )
        };
        let body: Value = runtime.block_on(execute()).unwrap().json().unwrap();
        assert!(body.get("errors").is_none(), "{body}");
        assert_eq!(body["data"]["stock"].as_array().unwrap().len(), count);
        assert_eq!(
            body["data"]["stock"][count - 1]["id"],
            (count - 1).to_string()
        );
        if fields == "id available" {
            assert_eq!(body["data"]["stock"][0]["available"], true);
        }
        c.bench_function(name, |b| b.to_async(&runtime).iter(execute));
    }
    runtime.block_on(router.shutdown());
}

criterion_group!(benches, connector_fetches);
criterion_main!(benches);
