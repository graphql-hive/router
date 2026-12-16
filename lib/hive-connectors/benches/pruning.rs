use criterion::{criterion_group, criterion_main, Criterion};
use hive_connectors::{
    mapping::{FieldSet, Selection, Variables},
    ConnectVersion,
};
use serde_json::{json, Value};

fn pruning(c: &mut Criterion) {
    let names = (0..50).map(|i| format!("field{i}")).collect::<Vec<_>>();
    let row = Value::Object(names.iter().map(|name| (name.clone(), json!(42))).collect());
    let input = Value::Array(vec![row; 1000]);
    let vars = Variables::default();
    let full = Selection::parse(&names.join(" "), ConnectVersion::V0_4).unwrap();
    let mut fields = FieldSet::default();
    fields.select(&["field0"]);
    fields.select(&["field49"]);
    let pruned = full.prune(&fields);

    let mut group = c.benchmark_group("apply_1000_rows_2_of_50_fields");
    for (name, mapping) in [("full", full), ("pruned", pruned)] {
        group.bench_function(name, |b| {
            b.iter(|| mapping.apply(&input, &vars, &mut 0).unwrap())
        });
    }
}

criterion_group!(benches, pruning);
criterion_main!(benches);
