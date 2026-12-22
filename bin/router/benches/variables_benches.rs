//! The variable path of one request: coercion of the client's variables, the coerced map
//! serialized to JSON, the run reading the variables back, and the first subgraph requests
//! written with them.
//!
//! ```text
//! cargo bench -p hive-router --bench variables_benches -- [filter]
//! ```
//!
//! Before timing, it prints the allocations each workload makes per request (count and bytes).
//!
//! Every workload runs twice:
//! - `decoded/<workload>` starts from the variables map, already decoded from JSON. Each request
//!   gets a clone of a map decoded up front, made before the clock (and the allocation count)
//!   starts. This isolates the router's own variable work.
//! - `raw/<workload>` starts from the request's variables JSON, so decoding it into the map is
//!   measured too, like the router's body parsing does it.
//!
//! `event/<workload>` is one subscription event: every event is a run of its own, which reads
//! the variables coerced once when the client subscribed.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use criterion::{criterion_group, criterion_main, BatchSize, Criterion};
use hive_router::executor::introspection::schema::{SchemaMetadata, SchemaWithMetadata};
use hive_router::executor::variables::{
    CoercedVariables, ValidationOptions, VariableDefinition, VariableDefinitions,
};
use hive_router::fast_exec::{ExecutionProgram, OperationRun};
use hive_router::pipeline::validation::fast;
use hive_router::query_planner::consumer_schema::ConsumerSchema;
use hive_router::query_planner::planner::{op, plan, print, schema};
use sonic_rs::Value;

struct Counting;
static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);

#[global_allocator]
static GLOBAL: Counting = Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new: usize) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            BYTES.fetch_add(new, Ordering::Relaxed);
        }
        System.realloc(ptr, layout, new)
    }
}

const SUPERGRAPH: &str = r#"
schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION) {
  query: Query
}

directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

scalar join__FieldSet
scalar link__Import

enum link__Purpose {
  SECURITY
  EXECUTION
}

enum join__Graph {
  SEARCH @join__graph(name: "search", url: "http://0.0.0.0:4200/search")
}

enum Op @join__type(graph: SEARCH) {
  EQ
  NE
  GT
  LT
  IN
}

enum SortBy @join__type(graph: SEARCH) {
  NAME
  PRICE
  CREATED
}

enum Dir @join__type(graph: SEARCH) {
  ASC
  DESC
}

input Condition @join__type(graph: SEARCH) {
  field: String!
  op: Op!
  value: String
  values: [String!]
}

input Filter @join__type(graph: SEARCH) {
  all: [Filter!]
  any: [Filter!]
  not: Filter
  where: Condition
}

input Sort @join__type(graph: SEARCH) {
  by: SortBy!
  dir: Dir! = ASC
}

input Page @join__type(graph: SEARCH) {
  first: Int = 20
  after: String
  sort: [Sort!]
}

type Product @join__type(graph: SEARCH, key: "id") {
  id: ID!
  name: String
  price: Float
}

type Query @join__type(graph: SEARCH) {
  product(id: ID!): Product
  search(filter: Filter, page: Page): [Product]
  many(
    a: Int
    b: Int
    c: String
    d: String
    e: Boolean
    f: Boolean
    g: ID
    h: ID
    i: Float
    j: Float
    k: Op
    l: Op
    m: SortBy
    n: Dir
    o: [String]
    p: Condition
  ): [Product]
}
"#;

/// A subscription whose events need an entity request, with a variable in both requests
const SUBSCRIPTION_SUPERGRAPH: &str = r#"
schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION) {
  query: Query
  subscription: Subscription
}

directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

scalar join__FieldSet
scalar link__Import

enum link__Purpose {
  SECURITY
  EXECUTION
}

enum join__Graph {
  SEARCH @join__graph(name: "search", url: "http://0.0.0.0:4200/search")
  STOCK @join__graph(name: "stock", url: "http://0.0.0.0:4200/stock")
}

scalar JSON @join__type(graph: SEARCH) @join__type(graph: STOCK)

type Product @join__type(graph: SEARCH, key: "id") @join__type(graph: STOCK, key: "id") {
  id: ID!
  name: String @join__field(graph: SEARCH)
  stock(warehouse: ID): Int @join__field(graph: STOCK)
}

type Query @join__type(graph: SEARCH) @join__type(graph: STOCK) {
  product(id: ID!): Product @join__field(graph: SEARCH)
}

type Subscription @join__type(graph: SEARCH) {
  matched(filter: JSON): Product @join__field(graph: SEARCH)
}
"#;

const SUBSCRIPTION: &str = "subscription ($filter: JSON, $warehouse: ID) { matched(filter: $filter) { id name stock(warehouse: $warehouse) } }";

const EVENT: &[u8] = br#"{"data":{"matched":{"__typename":"Product","id":"p1","name":"chair"}}}"#;
const ENTITY: &[u8] = br#"{"data":{"_entities":[{"stock":1}]}}"#;

struct Workload {
    name: &'static str,
    query: String,
    /// The requests cycle through these variables JSON texts, so the values change from one to
    /// the next. `None`: the request has no `variables` at all.
    variables: Vec<Option<String>>,
}

/// The arguments of `Query.many`, one of each kind of input
const MANY_ARGUMENTS: [(&str, &str); 16] = [
    ("a", "Int"),
    ("b", "Int"),
    ("c", "String"),
    ("d", "String"),
    ("e", "Boolean"),
    ("f", "Boolean"),
    ("g", "ID"),
    ("h", "ID"),
    ("i", "Float"),
    ("j", "Float"),
    ("k", "Op"),
    ("l", "Op"),
    ("m", "SortBy"),
    ("n", "Dir"),
    ("o", "[String]"),
    ("p", "Condition"),
];

/// `Query.many` once per prefix, each with its own 16 variables named `<prefix><argument>`
fn many_query(prefixes: &[&str]) -> String {
    let mut definitions = Vec::new();
    let mut fields = Vec::new();
    for prefix in prefixes {
        let mut arguments = Vec::new();
        for (name, ty) in MANY_ARGUMENTS {
            definitions.push(format!("${prefix}{name}: {ty}"));
            arguments.push(format!("{name}: ${prefix}{name}"));
        }
        let alias = if prefix.is_empty() {
            String::new()
        } else {
            format!("{prefix}: ")
        };
        fields.push(format!("{alias}many({}) {{ id }}", arguments.join(", ")));
    }
    format!(
        "query ({}) {{ {} }}",
        definitions.join(", "),
        fields.join(" ")
    )
}

/// The value of argument `index` in request `round`: each round sends different values
fn many_value(index: usize, round: usize) -> String {
    const OPS: [&str; 5] = ["EQ", "NE", "GT", "LT", "IN"];
    const SORT_BY: [&str; 3] = ["NAME", "PRICE", "CREATED"];
    const DIR: [&str; 2] = ["ASC", "DESC"];
    match MANY_ARGUMENTS[index].1 {
        "Int" => format!("{}", round * 16 + index),
        "String" => format!(r#""s{round}_{index}""#),
        "Boolean" => format!("{}", (round + index) % 2 == 0),
        "ID" if round % 2 == 0 => format!(r#""id{round}""#),
        "ID" => format!("{}", 100 + round),
        "Float" => format!("{round}.5"),
        "Op" => format!(r#""{}""#, OPS[(round + index) % OPS.len()]),
        "SortBy" => format!(r#""{}""#, SORT_BY[round % SORT_BY.len()]),
        "Dir" => format!(r#""{}""#, DIR[round % DIR.len()]),
        "[String]" => format!(r#"["x{round}","y"]"#),
        _ => format!(r#"{{"field":"f{round}","op":"EQ","value":"v{round}"}}"#),
    }
}

/// Values for every variable `many_query(prefixes)` defines, one JSON object per round
fn many_variables(prefixes: &[&str]) -> Vec<Option<String>> {
    (0..4)
        .map(|round| {
            let mut members = Vec::new();
            for prefix in prefixes {
                for (index, (name, _)) in MANY_ARGUMENTS.iter().enumerate() {
                    members.push(format!(r#""{prefix}{name}":{}"#, many_value(index, round)));
                }
            }
            Some(format!("{{{}}}", members.join(",")))
        })
        .collect()
}

/// Variables JSON texts every request sends
fn sent(texts: &[&str]) -> Vec<Option<String>> {
    texts.iter().map(|text| Some(text.to_string())).collect()
}

fn workloads() -> Vec<Workload> {
    vec![
        // the most common request: an operation without variables, with `"variables": {}` or
        // no `variables` at all
        Workload {
            name: "empty_object",
            query: r#"{ product(id: "p1") { id name price } }"#.to_string(),
            variables: sent(&["{}"]),
        },
        Workload {
            name: "no_variables",
            query: r#"{ product(id: "p1") { id name price } }"#.to_string(),
            variables: vec![None],
        },
        Workload {
            name: "simple",
            query: "query ($id: ID!, $withPrice: Boolean!) { product(id: $id) { id name price @include(if: $withPrice) } }".to_string(),
            variables: sent(&[
                r#"{"id":"p1","withPrice":true}"#,
                r#"{"id":"p2","withPrice":false}"#,
                r#"{"id":"p3","withPrice":true}"#,
                r#"{"id":"p4","withPrice":false}"#,
            ]),
        },
        Workload {
            name: "nested_input",
            query: "query ($filter: Filter!, $page: Page) { search(filter: $filter, page: $page) { id name } }".to_string(),
            variables: sent(&[
                r#"{"filter":{"all":[{"where":{"field":"name","op":"EQ","value":"chair"}},{"any":[{"where":{"field":"price","op":"LT","value":"100"}},{"not":{"where":{"field":"tag","op":"IN","values":["old","broken"]}}},{"all":[{"where":{"field":"stock","op":"GT","value":"0"}},{"not":{"any":[{"where":{"field":"color","op":"EQ","value":"red"}}]}}]}]}]},"page":{"first":10,"sort":[{"by":"PRICE","dir":"DESC"},{"by":"NAME"}]}}"#,
                r#"{"filter":{"all":[{"where":{"field":"name","op":"EQ","value":"table"}},{"any":[{"where":{"field":"price","op":"GT","value":"50"}},{"not":{"where":{"field":"tag","op":"IN","values":["new"]}}},{"all":[{"where":{"field":"stock","op":"GT","value":"5"}},{"not":{"any":[{"where":{"field":"color","op":"NE","value":"blue"}}]}}]}]}]},"page":{"first":25,"after":"c1","sort":[{"by":"CREATED","dir":"ASC"}]}}"#,
            ]),
        },
        Workload {
            name: "nested_defaults",
            query: r#"query (
                $filter: Filter = {all: [{where: {field: "name", op: EQ, value: "chair"}}, {any: [{where: {field: "price", op: LT, value: "100"}}, {not: {where: {field: "tag", op: IN, values: ["old", "broken"]}}}, {all: [{where: {field: "stock", op: GT, value: "0"}}, {not: {any: [{where: {field: "color", op: EQ, value: "red"}}]}}]}]}]}
                $page: Page = {first: 10, sort: [{by: PRICE, dir: DESC}, {by: NAME}]}
            ) { search(filter: $filter, page: $page) { id name } }"#.to_string(),
            variables: sent(&["{}"]),
        },
        Workload {
            name: "16_changing_variables",
            query: many_query(&[""]),
            variables: many_variables(&[""]),
        },
        Workload {
            name: "1_of_16_supplied",
            query: many_query(&[""]),
            variables: (0..4)
                .map(|round| Some(format!(r#"{{"a":{round}}}"#)))
                .collect(),
        },
        Workload {
            name: "64_changing_variables",
            query: many_query(&["w0", "w1", "w2", "w3"]),
            variables: many_variables(&["w0", "w1", "w2", "w3"]),
        },
    ]
}

/// What a request reads, prepared once like the router's caches do
struct Prepared {
    definitions: Arc<VariableDefinitions>,
    program: ExecutionProgram,
    /// The variables JSON texts as bytes, `None` when the request has none
    raw: Vec<Option<Vec<u8>>>,
    /// The same, decoded
    decoded: Vec<HashMap<String, Value>>,
}

/// The variables map the router gets from a request body: a missing or null `variables` is
/// an empty map
fn decode(raw: Option<&[u8]>) -> HashMap<String, Value> {
    let Some(raw) = raw else {
        return HashMap::new();
    };
    sonic_rs::from_slice::<Option<HashMap<String, Value>>>(raw)
        .unwrap()
        .unwrap_or_default()
}

fn prepare(workload: &Workload, s: &schema::Schema, metadata: &SchemaMetadata) -> Prepared {
    let doc = fast::parse(&workload.query).unwrap();
    let definitions = Arc::new(
        VariableDefinition::of_doc(&doc, None, metadata, ValidationOptions::default()).into(),
    );
    let o = op::parse(&workload.query, s).unwrap();
    let p = plan::plan(s, &o);
    let reqs = print::requests(&p);
    let program = hive_router::fast_exec::build(s, &p, &reqs);
    let raw: Vec<Option<Vec<u8>>> = workload
        .variables
        .iter()
        .map(|text| text.as_ref().map(|text| text.as_bytes().to_vec()))
        .collect();
    let decoded = raw.iter().map(|raw| decode(raw.as_deref())).collect();
    Prepared {
        definitions,
        program,
        raw,
        decoded,
    }
}

/// One request's variable work, from the client's map to the subgraph request bodies. Returns
/// the bytes written, so nothing gets optimized away.
fn request(
    prepared: &Prepared,
    s: &schema::Schema,
    metadata: &SchemaMetadata,
    variables: &mut HashMap<String, Value>,
) -> usize {
    let coerced = CoercedVariables::coerce(
        &prepared.definitions,
        variables,
        metadata,
        ValidationOptions::default(),
    )
    .unwrap();
    let bytes = if coerced.is_empty() {
        Vec::new()
    } else {
        sonic_rs::to_vec(&coerced).unwrap()
    };
    let mut run = OperationRun::new(&prepared.program, s, &bytes);
    let mut out = Vec::new();
    run.prepare_ready_requests(&mut out);
    out.iter().map(|r| r.body.len()).sum()
}

/// Where a request's variables start from
#[derive(Clone, Copy)]
enum Input {
    /// the map, decoded before the measured part
    Decoded,
    /// the JSON bytes, decoded inside the measured part
    Raw,
}

impl Input {
    fn name(self) -> &'static str {
        match self {
            Input::Decoded => "decoded",
            Input::Raw => "raw",
        }
    }
}

/// Allocations per request, averaged over many. For `Input::Decoded` the client's map is
/// cloned outside the count.
fn print_allocations(
    input: Input,
    workload: &Workload,
    prepared: &Prepared,
    s: &schema::Schema,
    metadata: &SchemaMetadata,
) {
    const REQUESTS: usize = 1000;
    let mut written = 0;
    ALLOCS.store(0, Ordering::Relaxed);
    BYTES.store(0, Ordering::Relaxed);
    for i in 0..REQUESTS {
        match input {
            Input::Decoded => {
                let mut variables = prepared.decoded[i % prepared.decoded.len()].clone();
                COUNTING.store(true, Ordering::Relaxed);
                written += request(prepared, s, metadata, &mut variables);
                COUNTING.store(false, Ordering::Relaxed);
            }
            Input::Raw => {
                let raw = prepared.raw[i % prepared.raw.len()].as_deref();
                COUNTING.store(true, Ordering::Relaxed);
                let mut variables = decode(raw);
                written += request(prepared, s, metadata, &mut variables);
                COUNTING.store(false, Ordering::Relaxed);
            }
        }
    }
    println!(
        "{}/{}: {:.1} allocations, {:.0} bytes per request ({} bytes of subgraph requests)",
        input.name(),
        workload.name,
        ALLOCS.load(Ordering::Relaxed) as f64 / REQUESTS as f64,
        BYTES.load(Ordering::Relaxed) as f64 / REQUESTS as f64,
        written / REQUESTS,
    );
}

/// The variables of a subscription, as JSON: a filter of `conditions` conditions
fn event_variables(conditions: usize) -> String {
    let conditions: Vec<String> = (0..conditions)
        .map(|i| format!(r#"{{"field":"f{i}","op":"EQ","value":"some text {i}","weight":{i}.5}}"#))
        .collect();
    format!(
        r#"{{"filter":{{"all":[{}]}},"warehouse":"w1"}}"#,
        conditions.join(",")
    )
}

/// One event of `SUBSCRIPTION`: a run of its own, answered with the event, then the entity
/// request it leads to. Returns the bytes written.
fn event(program: &ExecutionProgram, s: &schema::Schema, variables: &[u8]) -> usize {
    let mut run = OperationRun::new(program, s, variables);
    let mut out = Vec::new();
    let mut written = 0;
    for answer in [EVENT, ENTITY] {
        run.prepare_ready_requests(&mut out);
        let request = out
            .pop()
            .expect("the subscription, then its entity request");
        written += request.body.len();
        run.complete(request.ticket, bytes::Bytes::from_static(answer));
    }
    // gives the run's buffers back to the thread's pool, like the router does
    written + run.finish().0.len()
}

fn event_benchmark(c: &mut Criterion) {
    let s = schema::load(SUBSCRIPTION_SUPERGRAPH).unwrap();
    let consumer_schema = ConsumerSchema::new(SUBSCRIPTION_SUPERGRAPH, false).unwrap();
    let metadata = consumer_schema.schema_metadata();
    let o = op::parse(SUBSCRIPTION, &s).unwrap();
    let p = plan::plan(&s, &o);
    let program = hive_router::fast_exec::build(&s, &p, &print::requests(&p));
    let doc = fast::parse(SUBSCRIPTION).unwrap();
    let definitions = Arc::new(
        VariableDefinition::of_doc(&doc, None, &metadata, ValidationOptions::default()).into(),
    );

    let mut group = c.benchmark_group("variables");
    // about 100 bytes, 6 KB and 600 KB of variables
    for (name, conditions) in [("small", 1), ("medium", 100), ("large", 10_000)] {
        let mut sent = decode(Some(event_variables(conditions).as_bytes()));
        let coerced = CoercedVariables::coerce(
            &definitions,
            &mut sent,
            &metadata,
            ValidationOptions::default(),
        )
        .unwrap();
        let variables = sonic_rs::to_vec(&coerced).unwrap();

        // the first event fills the thread's pool, the rest are counted
        event(&program, &s, &variables);
        ALLOCS.store(0, Ordering::Relaxed);
        BYTES.store(0, Ordering::Relaxed);
        COUNTING.store(true, Ordering::Relaxed);
        black_box(event(&program, &s, &variables));
        COUNTING.store(false, Ordering::Relaxed);
        println!(
            "event/{name}: {} allocations, {} bytes per event ({} bytes of variables)",
            ALLOCS.load(Ordering::Relaxed),
            BYTES.load(Ordering::Relaxed),
            variables.len(),
        );

        group.bench_function(format!("event/{name}"), |b| {
            b.iter(|| black_box(event(&program, &s, &variables)))
        });
    }
    group.finish();
}

fn variables_benchmark(c: &mut Criterion) {
    let s = schema::load(SUPERGRAPH).unwrap();
    let consumer_schema = ConsumerSchema::new(SUPERGRAPH, false).unwrap();
    let metadata = consumer_schema.schema_metadata();
    let workloads = workloads();
    let prepared: Vec<Prepared> = workloads
        .iter()
        .map(|w| prepare(w, &s, &metadata))
        .collect();

    for input in [Input::Decoded, Input::Raw] {
        for (workload, prepared) in workloads.iter().zip(&prepared) {
            print_allocations(input, workload, prepared, &s, &metadata);
        }
    }

    let mut group = c.benchmark_group("variables");
    for (workload, prepared) in workloads.iter().zip(&prepared) {
        let mut next = 0;
        group.bench_function(format!("decoded/{}", workload.name), |b| {
            b.iter_batched_ref(
                || {
                    next += 1;
                    prepared.decoded[next % prepared.decoded.len()].clone()
                },
                |variables| black_box(request(prepared, &s, &metadata, variables)),
                BatchSize::SmallInput,
            )
        });
        let mut next = 0;
        group.bench_function(format!("raw/{}", workload.name), |b| {
            b.iter(|| {
                next += 1;
                let raw = prepared.raw[next % prepared.raw.len()].as_deref();
                let mut variables = decode(raw);
                black_box(request(prepared, &s, &metadata, &mut variables))
            })
        });
    }
    group.finish();
}

criterion_group!(benches, variables_benchmark, event_benchmark);
criterion_main!(benches);
