//! The JSONSelection runtime alone: no http, planning or response projection.
//!
//! `cargo bench -p hive-router --features testing --bench connector_mapping_benches`
//!
//! Every case has to evaluate without problems and within the evaluation budget, so a mapping
//! that starts to fail can't pass for a fast one.

use std::{hint::black_box, time::Duration};

use criterion::{criterion_group, criterion_main, Criterion};
use hive_router::query_planner::connector_mapping_bench::{Mapping, Variables};
use serde_json::{json, Map, Value};

const ROWS: usize = 1000;

/// Decodes a value the way the router does with a connector response.
fn document(value: &Value) -> sonic_rs::Value {
    sonic_rs::from_slice(&serde_json::to_vec(value).unwrap()).unwrap()
}

fn bench(c: &mut Criterion, group: &str, input: &Value, vars: &Variables, cases: &[(&str, &str)]) {
    let input = &document(input);
    let mut group = c.benchmark_group(format!("mapping/{group}"));
    for (name, text) in cases {
        let mapping = Mapping::parse(text);
        let mut problems = 0;
        let output = mapping.apply(input, vars, &mut problems);
        assert!(matches!(output, Ok(true)), "{text}: {output:?}");
        assert_eq!(problems, 0, "{text}");
        group.bench_function(*name, |b| {
            b.iter(|| mapping.apply(black_box(input), vars, &mut 0))
        });
    }
}

fn no_vars() -> Variables {
    Variables::new([])
}

fn rows(count: usize) -> Value {
    let rows: Vec<_> = (0..count)
        .map(|n| {
            json!({
                "id": n,
                "sku": format!("sku-{n}"),
                "label": format!("  Potted plant number {n}  "),
                "kind": format!("kind{}", n % 10),
                "price": n as f64 + 0.99,
                "count": n.to_string(),
                "active": n % 2 == 0,
                "missing": null,
                "tags": ["green", "indoor", "small"],
                "path": "home/plants/indoor/potted",
                "vendor": {"id": n % 50, "address": {"city": "Lisbon", "zip": "1000-001"}},
                "snake_case": {"first_name": "Ada", "last_name": "Lovelace", "home_town": "London"},
                "variants": [
                    {"id": 1, "color": "green", "stock": 3},
                    {"id": 2, "color": "blue", "stock": 0},
                    {"id": 3, "color": "white", "stock": 9}
                ]
            })
        })
        .collect();
    json!({ "items": rows })
}

/// Plain field selections, next to what it costs to decode the same response.
fn projection(c: &mut Criterion) {
    let input = rows(ROWS);
    let vars = no_vars();
    let body = serde_json::to_vec(&input).unwrap();
    c.bench_function("mapping/projection/baseline_decode_json", |b| {
        b.iter(|| sonic_rs::from_slice::<sonic_rs::Value>(black_box(&body)).unwrap())
    });
    bench(
        c,
        "projection",
        &input,
        &vars,
        &[
            ("three_fields", "$.items { id sku price }"),
            (
                "nested_object",
                "$.items { id vendor { id address { city zip } } }",
            ),
            ("nested_list", "$.items { id variants { id color stock } }"),
            ("copied_subtrees", "$.items { id vendor variants tags }"),
            ("list_of_ids", "$.items.id"),
            (
                "object_literal",
                "$.items->map({ id: @.id, sku: @.sku, price: @.price })",
            ),
            (
                "spread",
                "$.items { id ...vendor { vendorId: id } ...vendor.address { city } }",
            ),
            ("coalesce", "$.items { id label: $(missing ?? sku) }"),
        ],
    );
    // the overhead of one call, which entity connectors without a batch pay for every entity
    bench(
        c,
        "projection_single_object",
        &input["items"][7],
        &vars,
        &[("three_fields", "id sku price")],
    );
}

/// Few fields of wide rows, which is what pruning a wide mapping leaves, next to all of them.
fn wide_rows(c: &mut Criterion) {
    let names: Vec<_> = (0..50).map(|n| format!("field{n}")).collect();
    let row: Map<_, _> = names.iter().map(|name| (name.clone(), json!(42))).collect();
    bench(
        c,
        "wide_rows",
        &Value::Array(vec![Value::Object(row); ROWS]),
        &no_vars(),
        &[
            ("50_of_50_fields", &names.join(" ")),
            ("pruned_to_2_fields", "field0 field49"),
        ],
    );
}

/// Methods on the short values of each row.
fn row_methods(c: &mut Criterion) {
    let input = rows(ROWS);
    bench(
        c,
        "row_methods",
        &input,
        &no_vars(),
        &[
            ("trim", "$.items { v: label->trim }"),
            ("slice", "$.items { v: label->slice(2, 8) }"),
            ("get", "$.items { v: label->get(3) }"),
            ("split", "$.items { v: path->split('/') }"),
            ("math", "$.items { v: price->mul(100)->add(1) }"),
            ("gt_and_lt", "$.items { v: id->gt(10)->and($.id->lt(500)) }"),
            (
                "in_short_list",
                "$.items { v: kind->in(['kind1', 'kind2', 'kind3']) }",
            ),
            ("entries", "$.items { v: snake_case->entries }"),
            (
                "keys_to_camel_case",
                "$.items { v: snake_case->keysToCamelCase }",
            ),
            ("json_stringify", "$.items { v: vendor->jsonStringify }"),
        ],
    );
}

/// `match` evaluates its arms in order, so the cost depends on how late the value matches.
fn match_arms(c: &mut Criterion) {
    // kind0 to kind9 come last, after the arms that never match
    let arms: Vec<_> = (0..40)
        .map(|n| format!("['other{n}', {n}]"))
        .chain((0..10).map(|n| format!("['kind{n}', {n}]")))
        .collect();
    bench(
        c,
        "match_arms",
        &rows(ROWS),
        &no_vars(),
        &[
            ("50", &format!("$.items {{ v: kind->match({}, [@, -1]) }}", arms.join(", "))),
            (
                "abstract_type",
                "$.items { id ...kind->match(['kind0', { __typename: $('A') sku: $.sku }], ['kind1', { __typename: $('B') price: $.price }], [@, { __typename: $('C') label: $.label }]) }",
            ),
        ],
    );
}

/// Pairs of a list with another list, quadratic unless the runtime avoids it. `find` runs out of
/// the evaluation budget before 900 x 900, `in` near 1000 x 1000.
fn list_joins(c: &mut Criterion) {
    let ids = 500..1000;
    let mut input = rows(500);
    input["skus"] = ids.clone().map(|n| format!("sku-{n}")).collect();
    input["ids"] = ids.collect();
    bench(
        c,
        "list_joins",
        &input,
        &no_vars(),
        &[
            ("filter_in", "$.items->filter(@.id->in($.ids))"),
            (
                "filter_contains",
                "$.items->filter(@.id->as($id)->echo($.ids->contains($id)))",
            ),
            ("filter_in_strings", "$.items->filter(@.sku->in($.skus))"),
            (
                "find",
                "$.ids->map($(@)->as($id)->echo($.items->find(@.id->eq($id)) ?? 0))",
            ),
        ],
    );
}

/// Reading a small part of a large value. All of these could be independent of its size.
fn small_part_of_large_value(c: &mut Criterion) {
    let mut input = rows(ROWS);
    input["byId"] = json!({ "page": input["items"].clone() });
    bench(
        c,
        "small_part_of_large_value",
        &input,
        &no_vars(),
        &[
            ("get_from_object", "$.byId->get('page')->first.id"),
            ("slice_then_ids", "$.items->slice(0, 10)->map(@.id)"),
            ("as_whole_list", "$.items->as($all)->first.id"),
            ("filter_then_ids", "$.items->filter(@.active)->map(@.id)"),
            ("filter_then_fields", "$.items->filter(@.active) { id sku }"),
            ("find_last_then_id", "$.items->find(@.id->eq(999)).id"),
        ],
    );
}

/// Methods that go through one large value.
fn large_values(c: &mut Criterion) {
    let ints: Vec<_> = (0..100_000).map(|n| json!(n)).collect();
    let fields: Map<_, _> = (0..10_000)
        .map(|n| (format!("some_key_{n}"), json!(n)))
        .collect();
    let input = json!({
        "json": serde_json::to_string(&rows(ROWS)).unwrap(),
        "text": "lorem ipsum ".repeat(1 << 16),
        "ints": ints,
        "object": fields,
    });
    bench(
        c,
        "large_values",
        &input,
        &no_vars(),
        &[
            ("json_parse", "$.json->jsonParse"),
            ("split_words", "$.text->split(' ')"),
            ("ints_map_add", "$.ints->map(@->add(1))"),
            ("ints_filter", "$.ints->filter(@->gt(50000))"),
            ("ints_contains", "$.ints->contains(-1)"),
            ("ints_join", "$.ints->joinNotNull(',')"),
            ("object_entries", "$.object->entries"),
            ("object_camel_case", "$.object->keysToCamelCase"),
        ],
    );
}

/// Request variables read for every row, and the bodies built from them.
fn variables_and_requests(c: &mut Criterion) {
    let entities: Vec<_> = (0..ROWS)
        .map(|n| json!({"id": n.to_string(), "region": "eu"}))
        .collect();
    let vars = Variables::new([
        ("batch", document(&entities.into())),
        (
            "request",
            document(&json!({"headers": {"x-tenant": ["acme"]}})),
        ),
    ]);
    bench(
        c,
        "variables",
        &rows(ROWS),
        &vars,
        &[
            (
                "header_per_row",
                "$.items { id t: $request.headers.'x-tenant'->first }",
            ),
            (
                "local_per_row",
                "$.items->map(@.vendor->as($v)->echo({ id: $v.id, zip: $v.address.zip }))",
            ),
        ],
    );
    bench(
        c,
        "request_body",
        &json!({}),
        &vars,
        &[
            ("batch_ids_joined", "ids: $batch.id->joinNotNull(',')"),
            ("batch_objects", "entities: $batch { id region }"),
        ],
    );
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .sample_size(20)
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(1));
    targets = projection, wide_rows, row_methods, match_arms, list_joins,
        small_part_of_large_value, large_values, variables_and_requests
}
criterion_main!(benches);
