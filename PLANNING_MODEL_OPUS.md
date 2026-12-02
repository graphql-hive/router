# Apollo Connectors in Hive Router: which planning model?

Analysis only. Nothing in the repo was changed except this file. No tests were run. Apollo Router (ELv2) was read to understand behavior; no code is copied here.

## 0. Recommendation in one paragraph

Use **Option A, done the Hive way**: expand connectors at supergraph load, on the parsed supergraph AST, into one synthetic subgraph per `@connect`. Don't extract the subgraphs and re-compose them the way Apollo does. The rewritten `join__*` metadata gives each connector its own graph, a field set limited to what its selection produces, and derived keys (`$this`, `$batch`, `entity: true`, `__typename` for the namespace pattern). The unchanged Hive planner then plans connectors like any other subgraph. A load-time `ConnectorRegistry` (synthetic service name -> precompiled connector) and a `ConnectorExecutor` implementing the existing `SubgraphExecutor` trait turn the planner's ordinary subgraph operations (root fields with aliases, `_entities`, aliased `_entities` batches) into HTTP calls. The planner gets no connector code. The branch's planner hacks go away (11 planner files). Connector logic lives in two places: `expand` (load) and the executor (runtime).

Top reasons:

1. **Identity.** Hive's planner, optimizer, batcher, slack scheduler, defer machinery and executor all identify a unit of work by `service_name` (about 60 sites). A per-connector service identity makes every one of them correct without changing it. Option B has to add a second identity to each of those sites, or end up with a synthetic service name anyway. Apollo's native planner does exactly that: its merge identity is `connector.id.synthetic_name()`.
2. **The planner already solves the hard cases.** Partial field coverage, entity hops with derived keys, `@requires`, `@interfaceObject`, abstract types, `@defer`, progressive `@override`, mutation ordering and `BatchFetch` all come out of the normal graph and walker once the data says which graph provides what. Apollo needed about 1900 connector-specific lines (`connect.rs` and `index.rs`) plus about 10 follow-up fixes in two months to get the same results natively.
3. **Clean seams and TDD.** Expansion is a pure `Document -> Document` function with SDL snapshot tests. Planning uses the existing `testkit` snapshots unchanged. The executor can be tested on its own (GraphQL subgraph op in, HTTP calls and GraphQL response out). Traffic without connectors pays nothing: expansion returns early when there's no connect `link`.

Top risks: an exact output-shape analysis of JSONSelection (it decides which fields a synthetic graph declares), the completeness of the AST rewrite (implicit `@join__field`s, enums, inputs, interfaces, unions, interface objects), and an "original subgraph name" seam (override `from` names, subgraph-keyed config, telemetry). All are contained and testable (section 9).

## 1. Sources and method

- Hive: branch `apollo-connectors`, HEAD `1b8cea98`, 15 commits on `origin/main`. File:line refs are to this HEAD. `COMPARISON.md` and `DEFER_NOTES.md` were read first. Their file:line refs predate the rebase.
- Apollo: `/Users/enisdenjo/Develop/src/github.com/apollographql/router`, commit `5c5276e3` (`dev-v3.x`). Paths without a Hive prefix are Apollo paths.
- `@theguild/federation-composition`: GitHub `main` at `42cf041` (2026-12-01, package version 0.28.0), npm latest 0.27.3. Hive docs pages: router compatibility and federation support.
- Composition probe: `rover supergraph compose` with `federation_version: =2.12.1` into `/tmp/hive-connectors-compose/` (section 10). **Side effect:** rover auto-downloaded the `supergraph` v2.12.1 plugin to `~/.local/share/fnm/node-versions/v26.3.0/installation/lib/node_modules/@apollo/rover/node_modules/@apollo/rover-darwin-arm64/supergraph-v2.12.1`, because `APOLLO_ROVER_ALLOW_AUTOMATIC_DOWNLOAD` wasn't set. I didn't intend an install. Delete that file to undo it.

## 2. Facts that decide the question

### 2.1 How Hive's planner identifies work

- The data layer is the parsed supergraph AST. `SupergraphState::new` builds everything from the `join__*` directives: definitions, per-subgraph `SubgraphState`, `resolvable_in`, abstract types per graph, `EntityKeys` (`bin/router/src/query_planner/state/supergraph_state.rs:235-311`). The graph is built only from `SupergraphState` (`graph/mod.rs:159-186`). Change the `join__*` data and every derived structure stays consistent.
- A field without `@join__field` is owned by every graph that has `@join__type` on its type (`supergraph_state.rs:354`). An expansion has to make implicit ownership explicit before it changes a type's graph set.
- Entity moves go from a type's node in **any** graph to every graph with a resolvable `@key` on that type (`graph/mod.rs:689-720`). So a root-connector graph that only *returns* `Product` (no key) can hop to an entity connector's graph keyed on `id`. That is exactly the Apollo behavior.
- Keys made of `__typename` alone are already supported (`state/entity_keys.rs:105-138`), which covers the namespace pattern (section 5).
- Fetch identity is the service name everywhere. Some examples: `matches_entity_call` (`planner/fetch/fetch_step_data.rs:339-347`), root, deferred-root and entity step creation (`fetch_graph.rs:830, 877, 1026`), merges (`fetch_graph.rs:396, 3029`, `optimize/merge_without_delaying_children.rs:27`, `optimize/batch_multi_type.rs:610`, `fetch_graph/several_types.rs:250`), `BatchFetch` grouping (`query_plan/optimize.rs:526-640, 666`), cross-wave scheduling (`query_plan/slack.rs:1-12`) and mutation grouping (`optimize/turn_mutations_into_sequence.rs:30-60`). That's about 60 `service_name` sites in `planner/`.
- Subgraph operations are minified per target subgraph. That can produce named fragments (`ast/minification/mod.rs:15-33`, `plan_nodes/mod.rs:816-831`).
- The executor dispatches by subgraph name. `SubgraphExecutorMap` keeps `http_executors_by_subgraph[name][endpoint]` (`executor/executors/map.rs:776-790`) and builds it from `subgraph_endpoint_map` (`map.rs:271-330`). Every fetch goes through `SubgraphExecutorMap::execute` (`map.rs:344`): demand control, plugin hooks, timeouts, circuit breaker, then `SubgraphExecutor::execute` (`executors/common.rs:24-51`). Representations arrive pre-serialized in `raw_variable_values` (`execution/plan.rs:2662-2718, 2755`).

### 2.2 What any connector-aware planner must know

There are three facts per connector, whatever the model:

1. **Field availability.** Which fields, on which types, the connector's `selection` actually produces (its output shape).
2. **Entry condition.** The key that lets the planner enter it: `$this` paths for field connectors, `$this` or `$batch` for type connectors, `$args` for `entity: true`, `__typename` when there are none.
3. **Request identity.** Two connectors must never share a fetch. One connector called at several paths or with several aliases may share one.

Apollo states the first two outright: the native index "precomputes the two things expansion used to encode structurally" (`apollo-federation/src/connectors/index.rs:34-78`). Its native fetch graph uses the synthetic name for the third (`query_plan/incremental_planner/fetch_graph/mod.rs:1048-1062`, plus "never claim or be found in a reuse slot" at `:328-336`).

### 2.3 Apollo has both models

- **Expansion** (default, stable for about two years): it extracts the subgraphs, splits each connector into its own subgraph schema, re-merges them and carries over directives (`connectors/expand/mod.rs:105-215`, merge at `:171`, carryover at `:186`). Keys come from variables (`models.rs:373-420`, `expand/mod.rs:656-783`). Interface-object keys are copied as `resolvable: false` (`:785-844`). A `__typename` singleton key is used when there are no `$this` refs (`:846-865`). The synthetic name is `{subgraph}_{Type}_{field}_{index}` (`id.rs:102-112`). Example: `$this.c` on `User.d @requires(fields: "c")` becomes `@join__type(graph: CONNECTORS_USER_D_0, key: "c")` (snapshot `expand/tests/snapshots/supergraph@steelthread.graphql.snap`).
- **Native** (incremental "BULB" planner only): `build_connectors_without_expansion` (`expand/mod.rs:49-99`) is chosen because "the expensive virtual-subgraph expansion is skipped" (`apollo-router/src/spec/schema.rs:72-107`). It needs connector options and dropped "connector-subgraph edges" at five routing sites (`field_routing/routing.rs:881-891, 945-980, 1111, 1129, 1176-1290`), a separate commit path that partitions sub-selections by output shape and re-routes the rest (`field_routing/connect.rs:135-330`), and a connector-only "absorb covered fetches" pass (`fetch_graph/mod.rs:904-1013`). It landed on 2026-09-25 (`8d9fdb554`, `06675e376`). At least 9 planner fixes followed by 2026-11-18 (`3e9065a91`, `f72b4d806`, `1ccbc5c82`, `b3941256a`, `47ece16d2`, `98de6950b`, `b02bb9961`, `c1c64243e`, `3fabe8855`): keys without `@key`, `@interfaceObject` plus defer, `__typename` keys, "a field-level resolver provides only its own field", key and `@requires` availability judged from the shape, spreads, `@skip`/`@include` gating.
- In both models, runtime dispatch is **by service name** (`apollo-router/src/services/fetch_service.rs:105-125`). The connector runtime receives the planner's subgraph operation and branches on the entity-resolver kind (`apollo-router/src/plugins/connectors/make_requests.rs:25-55`). Plans are shown with labels substituted for synthetic names (`apollo-router/src/plugins/connectors/query_plans.rs:34-80`).

Hive's planner is graph and path based, like the legacy planner that Apollo pairs with expansion. Apollo's expansion cost comes from extract, merge and validate. An AST-level rewrite has none of that.

### 2.4 State of the branch after the rebase

The transport is attached to a `FetchNode` (`plan_nodes/mod.rs:264-277, 921-940`) and picked from the first root field or the single entity type (`connector_plan.rs:962-980, 1176-1193`). Keeping it correct already takes special cases in 11 planner files:

- the list-split heuristic, `fetch_graph.rs:2039-2100`
- `FetchStepFlags::CONNECTOR_LIST_ENTITY_SPLIT`, `fetch_step_data.rs:36`, checked in `optimize/utils.rs:396-405`, `merge_passthrough_child.rs:165-170`, `batch_multi_type.rs:29-34` and `slack.rs:155`
- a fail-closed `BatchFetch` exclusion, `query_plan/optimize.rs:395-398`
- a per-plan rebuild of the book, `fetch_graph.rs:3402`
- a display override, `plan_nodes/mod.rs:1108-1116`
- `FetchNode` grew by 8 B for every plan, `plan_nodes/mod.rs:1322`

Execution returns early, before end hooks, the circuit breaker and `summary` (`map.rs:502-530`). The structural bugs in `COMPARISON.md` section 7 (first root field only, aliases, `$this` overwriting, nested connectors) come from this model, not from bugs in its implementation.

## 3. Options

### Option A: expansion at load (recommended, as "A-Hive")

Rewrite the supergraph AST once: one `join__Graph` value per connector, `@join__type`/`@join__field`/`@join__implements`/`@join__unionMember`/`@join__enumValue` for that connector's footprint, derived keys, and removal of the original connector graph. The planner is untouched. `SubgraphExecutorMap` registers a `ConnectorExecutor` for each synthetic name.

Difference from Apollo's expansion: no extract, split and re-merge. Supergraph-level directives (`@authenticated`, `@cost`, `@inaccessible`, `@tag`, `@context`) stay on the definitions, so the whole "carryover" step disappears.

### Option B: transport on the fetch node, planner taught about connector boundaries

- **B1, the current branch.** Wrong by construction, see 2.4.
- **B2, native routing (Apollo BULB style).** The supergraph has no keys for implicit entities (`$this` without `@key`), so B2 must add synthetic entity edges. It also has to restrict field resolution under a connector by its output shape, and add a per-connector identity to every step creation, merge, batch, slack, reuse and defer site (2.1; `DEFER_NOTES.md` section 5 lists about 15 functions to audit). Many planning components read `join__*` data straight from `SupergraphState`: `resolvable_in` (`supergraph_state.rs:332-386`), `possible_types_in_subgraph`, `EntityKeys`, `interchangeable_types` (`graph/mod.rs:1834`), `required_fields` (`:2034`), `split_interface_fields` (`planner/mod.rs:267`) and normalization's `type_expand` (`ast/normalization/pipeline/type_expand.rs:205-240`). Each would need connector awareness or would disagree with the graph.

### Option C: synthetic nodes inside `Graph` only

Build per-connector graph nodes and edges from a connector index, and leave `SupergraphState` alone. This is the same idea as A, but in the wrong layer: everything that reads `SupergraphState` directly (listed in B2) would see a different world from the graph. Rejected.

### Option D: A plus plan-time precompiled connector calls on fetch nodes

Compile, at plan lowering, each connector fetch into a list of calls (alias, argument bindings, selection) stored on the `FetchNode`. This saves an operation parse per distinct subgraph operation. It puts connector types back into plan nodes, `BatchFetch`, defer display and the node-addon. An executor-side compile cache keyed by the operation hash gets the same result with zero planner coupling. Keep D as a later optimization, only if profiling ever asks for it.

## 4. Evaluation

| Criterion | A-Hive (expansion on the AST) | B1 (branch) | B2 (native routing) |
|---|---|---|---|
| Root fields, aliases, several root fields | Each connector is its own graph. Aliases of one connector share one fetch, and the executor makes one call per alias. | First field only, aliases lost | Yes, with connector-specific commit code |
| Type-level entity `$this`, `$batch` | Derived key on the type, `_entities` to the connector graph | Broken (first representation, object shape) | Yes, with synthetic edges |
| Field-level `$this` (`EntityField`) | Key on the parent from `$this` paths. The field lives only in its own graph. | Overwrites the type connector | Yes |
| `entity: true` | Key from `$args` on the return type; the same graph also serves the root field | Ignored | Yes |
| Partial coverage (field outside the root connector's selection) | Normal walker: the leaf path hops by key to the connector that has it | List heuristic only | Partition plus re-route code (`connect.rs`) |
| `@requires` and `$this` on non-key fields | Becomes part of the synthetic key (Apollo semantics). The planner fetches it first. | Missing | Special handling (`47ece16d2`) |
| Abstract types (v0.4), `@interfaceObject` | `@join__implements`/`@join__unionMember` for the footprint. `isInterfaceObject` copied, keys `resolvable: false` unless the connector resolves the entity. | Registration only | Special handling (`f72b4d806`) |
| Nullability | Executor and projection; same in every option | Partial | Same |
| `@defer` | Fetches are ordinary. Part propagation, merge scoping and `reads_from` already key on service plus part. | Each `DEFER_NOTES` section 5 item to audit | Special handling (`connector_defer` fixture) |
| Progressive `@override` | Copy `override`/`overrideLabel`/`usedOverridden` onto synthetic `@join__field`s. Needs an alias for override-from-connector (section 9). | Unverified | Special handling |
| Mutation order | Separate graphs give separate sequenced fetches (`turn_mutations_into_sequence.rs:30-60`). Aliases of one connector in one fetch run serially in the executor. | First field only | Yes |
| Batching | `BatchFetch` merges calls to the **same** connector across paths and dedupes representations. For `$batch` connectors that means fewer HTTP calls than Apollo. | Had to be disabled | Yes, per connector |
| Planning cost | More graphs and nodes, linear in connectors times footprint. Greedy best-path (`planner/best.rs:1-12`) keeps the combination cost bounded. Plans cached as today. | Low, but wrong | Extra branches on hot planning paths for everyone |
| Load time and memory | One AST pass plus parsing each connector once (needed anyway). No recomposition. | Book rebuilt per plan (`fetch_graph.rs:3402`) | Index at load |
| Traffic without connectors | Zero: early return when there's no connect `link`. No planner branches. `FetchNode` back to 296 B. | +8 B per `FetchNode`, flag checks | Branches in planner passes |
| Simplicity, no scattered hacks | All connector code in `expand` and the executor | 11 planner files | Many planner sites |
| Rust idioms and fit | `SubgraphExecutor` impl like `http.rs`/`websocket.rs`; typed errors through `PlannerError`; `Option<Arc<ConnectorRegistry>>` on `SupergraphState` | Ad hoc `Option<Box<..>>` threaded through phases | Identity duplicated |
| Testability | SDL snapshots, planner snapshots, executor unit tests, e2e | Weak | Planner-internal |
| Groundwork kept | Arg parsing, e2e harness, runtime HTTP pieces | n/a | Most planner hacks reworked |

## 5. How Apollo's behaviors fall out under A-Hive

Using the composed example in section 10 (`connectors` subgraph with `products`, `product(id) entity: true`, `createProduct`, `Product.reviews` via `$this.id`, `Review` type batch, `inventory.shippingCost @requires(price)`), expansion produces these graphs. Names follow Apollo's convention:

- `connectors_Query_products_0`: `Query.products`, `Product{id name}`. No key.
- `connectors_Query_product_0`: `Query.product`, `Product @key("id") {id name price}`.
- `connectors_Mutation_createProduct_0`: `Mutation.createProduct`, `Product{id name}`.
- `connectors_Product_reviews_0`: `Product @key("id") {id reviews}` (`id` is an input-only key field), `Review{id body}`.
- `connectors_Review_0`: `Review @key("id") {id body rating}`, batch.

What the planner does with them:

- `{ products { name price shippingCost reviews { rating } } }`:
  1. Root fetch to `products`.
  2. `_entities` to `product` for `price`.
  3. `_entities` to `inventory` for `shippingCost`, after `price`.
  4. `_entities` to `reviews` for `reviews {id body}`, then `_entities` to `Review_0` for `rating`.

  The `_entities` call for `rating` can merge with other `Review_0` calls in its wave into one `$batch` call. No connector code in the planner.
- `{ a: product(id:1){name} b: product(id:2){name} }`: one fetch to `product` with two aliased root fields. The executor makes two concurrent GETs and keys the results by alias.
- `{ products { id ... @defer { name } } }`: `products` has no key, so there's no self entity move. `name` rides in the primary fetch and only its delivery is deferred (`DEFER_NOTES.md` 1.4). That's correct and makes no second REST call.
- Namespace pattern (no `$this`): the key is `__typename`. Already supported.
- Virtual connector (no `http`): a graph like any other. The executor maps `{}` without HTTP.

## 6. Recommended design

### 6.1 Layout

- `bin/router/src/query_planner/connectors/`: spec and link resolution, models, JSONSelection (M1), templates (M2), `expand.rs`, `registry.rs`. It sits with the planner because it runs before `SupergraphState::new` and its output is planner input.
- `bin/router/src/executor/executors/connector.rs`: `ConnectorExecutor`, next to `http.rs` and `websocket.rs`. HTTP request building and response mapping stay in `executor/connectors/`.

### 6.2 Types (sketch)

```rust
// query_planner/connectors/model.rs
pub enum ConnectSpec { V0_1, V0_2, V0_3, V0_4, V0_5 }

pub enum ConnectorPosition {
    Field { type_name: String, field_name: String, index: usize },
    Type { type_name: String, index: usize },
}

pub struct ConnectorId {
    pub subgraph: String,          // original subgraph name
    pub position: ConnectorPosition,
    pub named: Option<String>,     // @connect(id:)
    pub source: Option<String>,    // @connect(source:)
}

pub enum EntityResolver { Explicit, Implicit, TypeSingle, TypeBatch }

pub struct Connector {
    pub id: ConnectorId,
    pub service_name: String,                 // "{subgraph}_{Type}_{field}_{i}", collision-checked
    pub label: String,                        // "[BATCH] products.api http: POST /reviews/batch"
    pub spec: ConnectSpec,
    pub entity_resolver: Option<EntityResolver>,
    pub transport: Option<HttpTransport>,     // None = mapping-only (v0.4)
    pub selection: JsonSelection,             // parsed once (M1)
    pub errors: ErrorSettings,                // message, source/connect extensions, isSuccess
    pub batch: Option<BatchSettings>,
    pub key: Option<String>,                  // derived resolvable key, a field set
    pub field: Option<ConnectedField>,        // args with defaults, output TypeNode
}

// query_planner/connectors/registry.rs
pub struct ConnectorRegistry {
    by_service: HashMap<String, Arc<Connector>>,
    origin: HashMap<String, String>,          // synthetic service -> original subgraph
}

// query_planner/connectors/expand.rs
pub enum Expansion {
    Unchanged,
    Expanded { document: SchemaDocument, registry: ConnectorRegistry },
}
pub fn expand(doc: &SchemaDocument) -> Result<Expansion, ConnectorLoadError>;

// executor/executors/connector.rs
pub struct ConnectorExecutor {
    connector: Arc<Connector>,
    endpoint: http::Uri,                  // source baseURL, for `endpoint()` and telemetry
    client: Arc<HttpClient>,              // the shared hyper client
    runtime: Arc<ConnectorSourceRuntime>, // override_url, $config, limits (M5)
    ops: OperationCache,                  // op hash -> Arc<ConnectorOperation>
}

enum ConnectorOperation {
    Root { kind: OperationKind, fields: Vec<RootFieldCall> },  // one call per response key
    Entities { aliases: Vec<EntitiesCall> },                    // `_entities` or `_e0: _entities`, ...
}
```

### 6.3 Load

`Supergraph::from_document` (`executor/plugins/hooks/on_supergraph_load.rs:221-248`) calls `Planner::new_from_supergraph` (`planner/mod.rs:125-157`):

1. `connectors::expand(parsed)?`. It returns `Unchanged` when no schema `@join__directive(name: "link")` points at `https://specs.apollo.dev/connect/`. That's one scan of the schema directives.
2. For each connector graph X:
   1. Resolve the local names of `connect` and `source` from the `link` join directive's `import`, honoring `{name, as}` and a `link` `as` namespace.
   2. Collect the `@source`s and `@connect`s whose `graphs` contain X.
   3. Parse everything into `Connector` and compute its output shape and derived key.
   4. Fail fast with `ConnectorLoadError { coordinate, reason }` on anything unparsable or unsupported. Hive can't compose connectors, so the router is the only validation point (section 10).
3. Rewrite the AST:
   1. **Graphs.** Add one `join__Graph` value per connector, with `@join__graph(name: <synthetic>, url: <X's url>)`.
   2. **Implicit ownership.** For every type that gets a synthetic `@join__type`, first make its fields' implicit ownership explicit: if a field has no `@join__field`, add one per remaining non-X graph that has `@join__type` on the type.
   3. **Footprint.** Add `@join__type(graph: S, key: <derived or none>, isInterfaceObject: <from X>)` on each type in the footprint. Add `@join__field(graph: S, type: <from X>, external: <input-only key field>, override/overrideLabel/usedOverridden: <from X>)` on each field. Add implements, union-member and enum-value entries for the footprint, and `@join__type` for argument input types, enums and scalars. Drop `requires` and `provides` (they're subsumed by the keys).
   4. **Remove X.** Drop X's enum value and every `join__*` directive that names X. Re-point unrelated `@join__directive(graphs: [..X..])` (for example `cacheTag`) to the synthetic graphs, and drop X's `connect`/`source`/`link` ones.
4. `SupergraphState::new(&expanded)`, with `connectors: Option<Arc<ConnectorRegistry>>` set on it. `ConsumerSchema` is still built from the **original** document (`planner/mod.rs:147`). The expanded document is dropped after state construction.
5. `RouterSupergraphRuntime::build` (`schema_state.rs:165-233`) passes the registry to `SubgraphExecutorMap::from_http_endpoint_map`. For synthetic names, register a `ConnectorExecutor` in `http_executors_by_subgraph[name][static_endpoint]` instead of `register_executor` (`map.rs:325`), and exclude the name from the global URL override expression (`global_url_override.ignore_subgraph`, as `map.rs:312-316` does) and from WebSocket routing (`config/subscriptions.rs:194-204`, `websocket.all` would otherwise match). Header rules: compile connector rules for synthetic names (M2.5). Subgraph `all` rules must not leak to REST APIs.

### 6.4 Plan

No changes. Fetches show `service: "connectors_Query_product_0"`. Labels are available from the registry for an exposed-plan or debug substitution, as Apollo does, if wanted later. The node-addon shows the same names, and its `connectorLabel`/`connectorLookupKey` fields go away.

### 6.5 Execute

`SubgraphExecutorMap::execute` (`map.rs:344`) runs as today: demand control, plugin start and end hooks, timeout, circuit breaker, `summary`. The resolved executor is the `ConnectorExecutor`.

1. `ops.get_or_compile(op hash, query)`: parse the GraphQL document, fragments included (minified operations have them). It yields root fields (response key, argument bindings to variables or literals with schema defaults, selection) or `_entities` aliases (representations variable, per-type selection).
2. Plan calls by `(entity_resolver, op shape)`:
   - root fields: one call per response key, concurrent for queries and serial in document order for mutations
   - `Explicit`/`TypeSingle`: one call per deduped representation, concurrent with a bound
   - `Implicit`: the same, the result goes under the connector field
   - `TypeBatch`: dedupe across **all** aliases, chunk by `maxSize`, one call per chunk, align results by key
3. Build HTTP requests (M2), apply the request limits, run them.
4. Map each response (M1/M3): `isSuccess`, content type, selection, errors. Errors are per item, with path `[alias]` or `[_entities, i]`.
5. Project through the operation's selection: response keys and aliases, `__typename` (declared type for concrete types, mapped `__typename` for abstract ones), fragments, `@skip`/`@include`. Return `SubgraphResponse` data keyed exactly as a GraphQL subgraph would. Hive's projection does null bubbling as usual.

The client request headers that `from` propagation and `$request.headers` need: keep one generic `client_request_headers` field on `SubgraphExecutionRequest` (the branch already has it, `common.rs:124-127`), read without converting to `http::HeaderMap`.

## 7. Groundwork: keep or replace

Keep:

- `JoinDirectiveDirective.args` and `graphql_value_to_json` (`federation_spec/join_directive.rs`), including the enum `graphs` handling. Expansion reads connector args through it.
- The e2e harness in `e2e/src/connectors.rs` (mock REST server, `TestRouter`). Its scenarios carry over once the fixtures are recomposed.
- Executor plumbing: the shared hyper client, form encoding, body reading, `SubgraphExecutorError::ConnectorExecutionError`. Most of the request and response semantics get rewritten in M2/M3 regardless of the model.

Replace or remove:

- `ConnectorPlanBook`/`ConnectorFetchKey`/`__entity` keying, the field hints, and the list-split helpers (`connector_plan.rs:469-588, 962-1193`). They become `Connector` and `ConnectorRegistry`.
- In the planner: the `fetch_graph.rs` split block and `Builder.connector_book` (`:2039-2100, 3364, 3402`), the flag and its 5 checks, `optimize.rs:395-398`, `FetchNode.connector`/`ConnectorFetch`, the display override, the size bump, and the book passed through `query_plan.rs` and `planner/mod.rs`.
- In the executor: the early return in `map.rs:502-530`, `connector_transport`/`connector_lookup_key` on `SubgraphExecutionRequest`, and `ntex_to_http_header_map` per request.
- The node-addon d.ts fields, `query_planner/tests/connectors_supergraph.rs`, the hand-written fixtures, and `tmp-connector-test/`.
- `SupergraphState.schema_join_directives`, `type_join_directives` and `join_directives` have no consumer once expansion reads the AST. Drop them unless another feature needs them.
- `json_selection.rs`: replace with the spec-faithful parser (M1). That's independent of this decision, but expansion needs its shape analysis.

## 8. Testing, TDD order

1. **Expansion snapshots.** For each scenario, input = a rover-composed supergraph (with its source SDL checked in) and output = the expanded SDL (insta). Scenarios by behavior, mirroring Apollo's expansion test names but not their files: simple root, `entity: true`, `$this` field, type single, type batch, composite and nested keys, namespace (`__typename`), sibling fields, a type used twice, interface object, v0.4 match on abstract types, override in both directions, renamed imports, mixed with GraphQL subgraphs.
2. **Consistency checks** on the expanded fixtures:
   - `SupergraphState::new` plus `Graph::graph_from_supergraph_state` succeed.
   - Every synthetic field is inside its connector's shape.
   - Every non-X field ownership is unchanged.
   - The consumer schema SDL is byte-identical to the one built without expansion.
3. **Planner snapshots** with the existing `testkit::build_query_plan` (`tests/testkit.rs:58-142`). Scenarios named after the incremental planner's connector fixtures (behaviors only): `root_field`, `entity_resolver`, `two_resolvers`, `chained_key_hop`, `graphql_key_not_in_shape`, `requires_partly_in_shape`, `value_type_partial_shape`, `nested_reference_*`, `interface_object*`, `same_key_union_members`, `batch`, `defer`, `mixed`. Add multiple aliases, mutations and progressive override. Use `defer_plans`-style snapshots for defer.
4. **Executor unit tests**: `ConnectorExecutor` against a mock server. Subgraph op plus variables plus representations in, assert HTTP calls (count, concurrency, order for mutations) and the GraphQL response (aliases, `__typename`, per-item errors, batch alignment).
5. **e2e**: the existing harness with recomposed supergraphs.

## 9. Risks and unknowns for A-Hive

1. **Output-shape exactness.** Claiming too much makes the planner ask a connector for a field it never returns, which silently yields null. Claiming too little produces extra hops or unplannable queries. v0.4 `->match` discriminators, spreads and literals need care. Apollo hit this natively too (`47ece16d2`, `b02bb9961`). Mitigation: a shape analysis on the parsed AST, conservative (prefer under-claiming), with shape unit tests per construct.
2. **AST rewrite completeness**: implicit `@join__field` materialization, enum values per graph, input types, `@join__implements` for interfaces implementing interfaces, interface objects. Mitigation: the consistency checks in section 8, and a debug dump of the expanded SDL (a dev-cli subcommand) for bug reports.
3. **The original-name seam.** Some things name the original subgraph:
   - override from a connector graph: Hive matches `override_value == subgraph_name` (`graph/mod.rs:1094-1098`) and `subgraph_exists_by_name(override)` (`type_expand.rs:219-227`)
   - subgraph-keyed config: `traffic_shaping.subgraphs`, `headers.subgraphs`, `error_masking.subgraphs`, demand-control budgets, `warn_unknown_subgraphs` (`schema_state.rs:147-233`)
   - telemetry and usage labels

   Mitigation: `registry.origin` plus a small, generic "subgraph alias" lookup in those spots. Apollo keeps the same mapping (`index.rs` `service_subgraphs`). Overrides *to* connectors need nothing (`testdata/progressive-override.graphql:63`).
4. **Key fields that are only inputs.** Mark them `external` in the synthetic graph, so the planner never reads them from the connector, and still echo `__typename` and key fields from the representation in the executor. Verify with a planner test that Hive's entity moves accept external key fields in the target graph. Fed1 supergraphs already do this.
5. **Cost model.** The planner counts one request per (service, wave). A `TypeSingle` connector makes one HTTP call per representation. When a type has both a per-item and a batch connector, the planner can't tell them apart, and slack may delay calls to "share" a request that saves nothing. Same blindness as Apollo's legacy planner. A generic per-subgraph planner weight can follow later if needed.
6. **Operation shapes the executor must accept**: aliased root fields, `_entities` and aliased `_entities` (BatchFetch), context-group variants written per request, named fragments, root `__typename`. A closed list, tested in step 4.
7. **Planning time with hundreds of connectors**: unmeasured. Add a connector-heavy fixture to `benches/qp_benches.rs` before tuning.
8. **Plugins** see synthetic subgraph names in `on_subgraph_execute`. Document it. A connector-level hook is M5.

## 10. Composition fact check (fixture strategy)

- **Hive's composition doesn't support `@connect`/`@source`.**
  - `@theguild/federation-composition` knows federation spec versions `v2.0` to `v2.9` only (`src/specifications/federation.ts:342`). Any other version throws `UNKNOWN_FEDERATION_LINK_VERSION` (`:22-38`). Connectors need federation v2.10 or later (Apollo's version matrix).
  - The source has no `connect` spec. `join__directive` and `join__DirectiveArguments` appear only in an allow-list of supergraph names it tolerates and strips when *reading* a supergraph (`src/graphql/supergraph-spec.ts:32-45`, used at `transform-supergraph-to-public-schema.ts:135,187`). It never emits them.
  - Hive's own pages agree. The federation support page says the registry composes "v2.0 through v2.9" and "Apollo Connectors and `@cacheTag` are not supported yet". The router compatibility page lists Apollo Connectors as "Not supported at the moment".
  - So today a connector supergraph has to come from Apollo composition: rover, GraphOS, or Hive Console's external composition running `@apollo/composition`.
- **What Apollo composition emits** (rover, composition 2.12.1, connect v0.3, `@connect` imported **as `@http`**; full output in `/tmp/hive-connectors-compose/supergraph.graphql`):

```graphql
schema
  @link(url: "https://specs.apollo.dev/connect/v0.3", for: EXECUTION)
  @join__directive(graphs: [CONNECTORS], name: "link", args: {url: "https://specs.apollo.dev/connect/v0.3", import: [{name: "@connect", as: "@http"}, "@source"]})
  @join__directive(graphs: [CONNECTORS], name: "source", args: {name: "api", http: {baseURL: "https://api.example.com/v1", headers: [{name: "x-api-key", value: "{$config.key}"}]}, errors: {message: "error.message"}})
{ query: Query mutation: Mutation }

enum join__Graph {
  CONNECTORS @join__graph(name: "connectors", url: "http://ignored")
  INVENTORY @join__graph(name: "inventory", url: "http://localhost:4001")
}

type Product @join__type(graph: CONNECTORS, key: "id") @join__type(graph: INVENTORY, key: "id") {
  price: Float @join__field(graph: CONNECTORS) @join__field(graph: INVENTORY, external: true)
  reviews: [Review] @join__field(graph: CONNECTORS) @join__directive(graphs: [CONNECTORS], name: "http", args: {source: "api", http: {GET: "/products/{$this.id}/reviews"}, selection: "id body"})
  shippingCost: Float @join__field(graph: INVENTORY, requires: "price")
}

type Review @join__type(graph: CONNECTORS, key: "id")
  @join__directive(graphs: [CONNECTORS], name: "http", args: {source: "api", http: {POST: "/reviews/batch", body: "ids: $batch.id"}, selection: "id body rating"}) { ... }

type Query @join__type(graph: CONNECTORS) @join__type(graph: INVENTORY) {
  products(first: Int): [Product] @join__field(graph: CONNECTORS) @join__directive(graphs: [CONNECTORS], name: "http", args: {source: "api", http: {GET: "/products", queryParams: "limit: $args.first"}, selection: "id name"})
  product(id: ID!): Product @join__field(graph: CONNECTORS) @join__directive(graphs: [CONNECTORS], name: "http", args: {..., entity: true})
}
```

Consequences:

1. The `join__directive` `name` is the **local (possibly renamed) directive name**. The spec version and import mapping exist per graph only in the schema-level `name: "link"` join directive. The branch matches the literal `"connect"`/`"source"` (`connector_plan.rs:477-480, 738`), so it misses renamed imports.
2. All values are GraphQL literals: strings for templates and JSONSelections, objects and lists for `http`/`headers`.
3. The connector graph keeps its routing URL. Apollo's own testdata uses `"none"`.
4. The supergraph advertises every field the connector subgraph declares (for example `Product.price` in `CONNECTORS`), even though only `product(id:)` produces it. Without expansion or shape-aware routing, a planner would wrongly ask `products` for `price`.

Fixture strategy: check in source subgraph SDL, a `supergraph.yaml` with a pinned `federation_version` and the generated supergraph, plus a regenerate script. Composition 2.12.1 covers up to connect v0.3. v0.4 fixtures need composition 2.14.1 or later, which isn't in the local rover plugin cache (`~/.rover/bin` has 2.3.2 and 2.12.1). Generating them means downloading that plugin, which is your call. Write the scenarios from the public docs, not from Apollo's ELv2 testdata files.

## 11. Suggested order

1. M1 parser plus shape analysis (only the shape part blocks this decision).
2. `expand` plus `ConnectorRegistry`, with SDL snapshots and consistency checks.
3. Revert the planner hacks, then add planner snapshots on expanded fixtures.
4. `ConnectorExecutor` for root fields (aliases, mutations), then entities, then batch, then abstract types and virtual connectors.
5. Alias seam (override `from`, config, telemetry) and connector header rules.
6. Rewrite the e2e fixtures with rover and port the scenarios.
