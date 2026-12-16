# Plugin API that works on both pipelines

Status: draft. Builds on `kamil-on-execute-abstract` (operation, schema and data views).

## Goal

Every plugin hook works on the regular pipeline and on the fast pipeline, so the router can run
the fast pipeline with plugins registered, and later drop the regular one, without plugins
noticing which one ran.

## Rules

1. **No plugins, no cost.** A router without plugins runs exactly what it runs today.
2. **A plugin pays only for what it uses.** Registering a plugin doesn't move a request off the
   fast pipeline. Calling a view builds what the view needs, the first time it's called, for that
   request only. Nothing is built "in case a plugin asks".
3. **Edits are recorded, not applied to a tree.** Plugins that change data or requests leave a
   list of changes; the writer applies them while it writes. No pipeline builds a mutable copy
   of the response because a plugin might edit it.
4. **No public field shows how the router stores things.** Router types (`QueryPlan`, `Planner`,
   the planner AST, graphql-tools documents, `Value`) are `pub(crate)`. Plugins get views and
   setters.

## 1. The router learns which hooks a plugin implements

Plugin authors don't list their hooks. The router finds out by itself:

- **The default bodies return a hidden marker.** Today a default hook body is
  `start_payload.proceed()`. It becomes `start_payload.default_impl()`, a `#[doc(hidden)]`
  variant of the hook's result that means "this plugin doesn't implement this hook". Authors
  never write it. Rust has no `super` call, so an overriding body can't return it by accident.
- **The router remembers it.** The first time a plugin's hook returns the marker, the router
  sets a bit for that plugin and that hook in an atomic bitset kept per plugin set, and never
  calls that hook again. That also saves a boxed future per hook per request on the regular
  pipeline.
- **The gate reads the bits.** Until it has seen a hook, the router treats it as implemented,
  so a request that might need it stays on the regular pipeline, which is safe.
  - Every hook that runs on a plain query is seen on the first request after startup, and every
    request after that is decided by the bits.
  - The hooks that run before the gate (HTTP, params, parse, validation, analysis) don't count:
    they run the same way on both pipelines (section 2).
  - The rule: a request runs fast when every hook after the gate (`on_query_plan`,
    `on_execute`, subgraph) is either known to be unimplemented or has a fast backend
    (`FAST_READY`, section 3).
  - **A start hook counts as its end hook too.** A plugin adds an end hook from inside its start
    hook (`payload.on_end(...)`), per request, after the gate has already picked the pipeline.
    So a start hook is fast-ready only when its end hook is: `on_execute` start and end get
    their fast backends together, and so do the subgraph hooks' start and end. Two of the three
    known plugin sets (section 4) add an `on_execute` end hook this way.
- **This is only for the rollout.** Once every hook has a fast backend, the gate stops checking
  plugins, and the marker is kept only to skip calls.

## 2. Hook by hook

"Fast cost" is what the fast pipeline pays when a plugin uses the hook. "—" means nothing beyond
calling the hook.

### Already fine on both

`on_http_request`, `on_graphql_params`, `on_graphql_error`, `on_plugin_init`, `on_shutdown`.
They see the HTTP request, the params or an error, and none of those depend on the pipeline.
Fast cost: —.

### `on_graphql_parse`

| Today | Draft |
|---|---|
| end: `pub document: Arc<graphql_tools::Document>` (read and replace) | `fn operation(&self) -> Option<OperationView>`: the operation picked by name, read from fast-validate's parse |

- The end payload doesn't carry the params today. The router passes it the operation name and
  the raw variables, the way `on_graphql_validation` gets them on the branch, so the view can pick
  the operation and fill in variables. A known plugin captures both from the start payload by
  hand today.
- No schema at parse time: fields know their parent type from fragments and the root, but
  `type_name()` is `None`. A plugin that needs field types reads the same view in
  `on_graphql_validation`.
- Introspection fields are there, which is why a known plugin reads the operation here and not
  in `on_execute`.
- Replacing the document is dropped: no known plugin does it, and query replacement (APQ) works
  in `on_graphql_params`, which stays as it is.

Fast cost: the view walks fast's flat tables, with no conversion.

### `on_graphql_validation`

| Today | Draft |
|---|---|
| `pub schema: Arc<ConsumerSchema>`, `pub document: Arc<QueryDocument>` | `fn operation()` (already on the branch), `fn schema() -> SchemaView` |
| `with_validation_rule(impl graphql_tools::ValidationRule)` | `with_rule(\|op: &OperationView, schema: &SchemaView, errors: &mut Errors\|)` |
| `with_validation_plan(ValidationPlan)` | removed; no known plugin replaces or trims the built-in rules |
| `pub errors` | `fn add_error`, read-only `fn errors()` |

- Plugin rules run after the built-in rules, each as its own walk over the view.
- A rule is a closure that owns its state: `impl Fn(..) + Send + Sync + 'static`. A known plugin's
  `@oneOf` rule carries `Arc` state built on supergraph load and must outlive the hook call, so
  `with_rule` can't borrow from the payload or the hook's stack.
- Skipping a built-in rule waits until someone asks; then it's a `#[non_exhaustive]` rule enum
  that fast-validate reads as a skip set.
- Fast cost: one walk per plugin rule.

### `on_graphql_analysis`

| Today | Draft |
|---|---|
| `pub filtered_operation_for_plan: &OperationDefinition` | `fn operation() -> OperationView` |
| `filter_operation(visitor)` (already neutral: names only) | unchanged |

- The fast planner needs to plan "the client's text minus these selections". `op.rs` already
  drops `@skip(if: true)` selections while parsing, and a rejected-paths mask works the same way.
- The program cache key adds a hash of the mask. With no rejections, the key is the same as
  today.
- Fast cost: one extra cached program per distinct mask.

### `on_query_plan`

| Today | Draft |
|---|---|
| `pub planner: &Planner`, `pub filtered_operation_for_plan` | removed; `fn operation() -> OperationView` |
| end: `fn query_plan() -> &QueryPlan` | removed; nothing in its place until a plugin asks |
| short-circuit with a response | unchanged |

- No known production plugin implements this hook; only two example plugins do.
- Planning a different plan from a plugin goes away. Neither example plugin does it.
- The progressive-override plugin resolves labels here through the request context. On the fast
  pipeline the labels are worked out before planning (`labels_on`), so this hook runs before
  that step. That needs no API change, only the call order.
- Fast cost: —.

### `on_execute` start

| Today | Draft |
|---|---|
| `pub query_plan: &QueryPlan` | removed |
| `pub operation_for_plan: &OperationDefinition` | removed; `fn operation()` is already on the branch |
| `pub variable_values: &Option<HashMap<..>>` | `fn variables()`, `fn variable(name)` |
| — | `OperationView::cache_key() -> u64`: stable for an operation and its supergraph |
| — | `OperationView::print() -> String`: normalized text, built on demand |
| `end_with_response(PlanExecutionOutput { body, error_count, status_code })` | unchanged: the three fields stay public |

- `PlanExecutionOutput` is the response a plugin sends instead of running the operation: bytes, an
  error count and a status. It says nothing about how the router stores data, so rule 4 doesn't
  touch it. A known plugin builds it by hand to reject invalid `@oneOf` variables.

- `response_cache` keys on `format!("{}", query_plan)`, which prints the whole plan on every
  request. `cache_key()` replaces it: the fast side already has a hash-consed signature per
  selection set (`set_sig`), and the regular side has the normalized hash.
- `usage_reporting` calls `operation_for_plan.to_string()`. `print()` gives the same text,
  built only for that plugin.
- Fast cost: `cache_key()` is free on the fast side. `print()` costs only the plugin that calls
  it.

### `on_execute` end: `ResponseData`

This is the one that matters for speed. The fast pipeline never builds a `Value` tree: it writes
the response straight from the subgraph bodies.

The public API stays as the branch has it: `root()`, `root_mut()`, `walk_objects`, `set`,
`set_null`, `set_null_with_error`, `to_json`. Underneath, the storage changes to:

- **Reading.** A cursor over fast-exec's run state (the bodies plus the program), which walks
  the response the way the writer would and gives `ObjectRef` and `ValueRef`. The type names and
  non-null flags come from the fast schema.
- **Editing.** `set` and `set_null` push `(response path, change)` onto a patch list. The writer
  applies the patches while it writes, and bubbles a null in a Non-Null position the same way it
  already bubbles a subgraph null.
- **On the regular pipeline,** the same patch list is applied to its `Value`. That's what the
  branch does today, just recorded first.
- **Setting all of `data` to null** is a patch at the empty path (`root_mut().set_null()`). A known
  plugin does exactly this, after checking whether any non-introspection root field got data.
  It checks today whether a root key is present in `Value`; the views read a missing field and a
  null one alike, so a nullable root field that came back `null` now counts as empty. Tell that
  user when the change ships.
- **Removing a list item** (`ListMut::retain`) is a patch kind only if the `@hidden` case
  confirms it needs one: hiding a field in introspection takes it out of `__Type.fields`, and
  nulling the item bubbles through `[__Field!]`. The writer then shifts the indexes of later
  patches in that list. Introspection falls back to the regular pipeline anyway (see "What this
  doesn't change"), so that patch only has to work there at first.

Fast cost:
- Nothing when no plugin implements `on_execute`.
- A plugin that only reads pays for one walk.
- A plugin that edits pays for the walk plus one check per patch while writing.
- No tree is built either way.

### `on_subgraph_execute` / `on_subgraph_http_request`

| Today | Draft |
|---|---|
| `SubgraphExecutionRequest` with pub `query`, `variables`, `raw_variable_values`, `document_name_write_pos`, `custom_scalar_paths`, `connection_fingerprint` (and, on `kamil-fast-qp`, `body`, `unparsed_body`, `query_hash`, `is_query`) | private fields; `fn query() -> &str`, `fn operation_name()`, `fn set_operation_name(String)`, `fn variables()` (parsed on first call), `fn headers_mut()`, `fn add_extension`, `fn set_dedupe` |
| `SubgraphResponse { pub data: Value, pub errors, pub extensions, pub bytes, .. }` | private; `fn errors()`, `fn add_error`, `fn extensions()`, `fn remove_extension(key)`, `fn headers()`, `fn status()` |
| `OnSubgraphHttpRequestHookPayload { pub body: Vec<u8> }` | `body: Bytes`, `fn set_body` |

- Fast keeps the query's span inside its prebuilt body, so `query()` is a slice and needs no
  parse.
- **Operation names stay writable.** A known plugin strips the `__<fetch step>` suffix the router
  adds to subgraph operation names. On the fast pipeline the name sits inside the prebuilt body;
  `set_operation_name` rewrites it at `document_name_write_pos`, once, for that request. A router
  option to leave the suffix off would let that plugin go away; worth adding next to the setter.
- **Extensions stay readable and removable.** A known plugin takes `extensions` and `debugInfo`
  out of subgraph responses before the client sees them.
- **No `data()` or `set_data()`.** No known plugin reads or replaces subgraph data; they read
  errors, extensions, headers and status. Add a view (the branch's `SubgraphData` design) when
  someone asks.
- A changed `SubgraphResponse` (errors or extensions) is serialized back to bytes once, and only
  when a plugin changed it.
- This also fixes two fast e2e gaps: fast hardcodes `dedupe: false`, and custom executors see an
  empty operation text.
- `subgraph_response_cache` and `multipart` read `execution_request.query` and `.variables`.
  They move to `query()` and `variables()`.
- Fast cost: — for headers, extensions and the operation name; a parse only when a plugin reads
  `variables()`.

### `on_supergraph_reload` and `set_supergraph`

| Today | Draft |
|---|---|
| `pub new_ast: Document` | `fn schema() -> SchemaView` (already on the branch), `fn sdl() -> &str`, `fn set_sdl(String)` |
| `SupergraphData { pub planner, pub supergraph_schema, pub metadata, pub cache_id, .. }` | fields `pub(crate)`; `fn cache_id() -> u64` and `fn name() -> &str` stay |
| `PublicSchema { pub document, pub sdl }` | `sdl`, plus `fn schema() -> SchemaView` over the public schema |
| `Supergraph::from_document(Document)` | `Supergraph::from_sdl(&str)` next to `filter` / `filter_with` (already on the branch) |

- `Supergraph` builds its `FastSchema` too, so a supergraph a plugin picked per request runs
  fast.
- **`cache_id` stays public.** A known plugin keys its per-project supergraph variants by it, so a
  reload drops the variants built from the old one.
- **The public schema gets a view.** A known plugin collects `@deprecated` fields from the
  public schema, not the supergraph, on reload.
- That plugin builds its variants today by pruning the supergraph AST (~1,400 lines) and calling
  `Supergraph::from_document`; `filter_with` on a snapshot replaces both.
- `replace_schema` edits the graphql-tools `Document` by hand. It moves to `filter`.
- `response_cache` walks `new_ast`. It moves to `schema()`.
- Fast cost: at load time only. Plugins already cache built supergraphs.

## 3. Rollout

1. Merge `kamil-on-execute-abstract`.
2. **One breaking release, regular pipeline only.** Make the fields in section 2 private, add the
   accessors, switch the default hook bodies to the marker, and move the example plugins over. Users migrate once, together with
   the `data` change already on the branch. That change is a removal, so the changeset can't stay
   `minor`.
   - Every known plugin set reads at least one field this makes private, and one is several
     versions behind. Where it costs nothing, keep the old public field for one release with
     `#[deprecated]` next to its accessor (`operation_for_plan`, `variable_values`, `new_ast`,
     the validation `document`). `data` can't keep its old type, so that one breaks outright.
3. **Fast backends, one hook at a time, ordered by what known plugins use** (section 4), so each
   step moves a real plugin set onto the fast pipeline instead of only the last one. Each lands
   with its bit in `FAST_READY`, an e2e run in `strict` mode with a plugin that implements only
   that hook, and a no-plugin perf check against the previous commit.
   1. The neutral five.
   2. Subgraph execute and subgraph HTTP, start and end together: all three known sets use them.
   3. Validation (`with_rule`, the operation and schema views).
   4. `on_execute` start and end together. After this step, set 2 runs fast.
   5. Analysis (`filter_operation` as a planner mask). After this, set 1 runs fast, except its
      introspection requests, which fall back anyway.
   6. Parse, and a fast `Supergraph` for `set_supergraph` picks. After this, set 3 runs fast.
   7. Supergraph reload.
   8. `on_query_plan` last: no known production plugin implements it.
4. Fast on by default, once the earlier fast-on e2e checklist is clean.

## 4. Known plugin sets

What three production plugin sets do after the gate, from their authors' notes and one set's
source. They pick the rollout order and the gaps this draft closes. Names are left out on
purpose.

| Set | Hooks after the gate | What they need from this draft |
|---|---|---|
| 1: auth, rate limits, APQ, schema directives | `on_graphql_analysis` (`filter_operation`), `on_execute` start and likely end, subgraph execute | the planner mask, `operation()` with variables, `extensions()` / `remove_extension`, maybe `ListMut::retain` for `@hidden` |
| 2: logging, metrics, input checks, error masking (14 plugins) | validation rules, `on_execute` start only, subgraph execute and HTTP | `with_rule` owning its state, `PlanExecutionOutput` fields, `set_operation_name`, `set_body` |
| 3: per-project feature toggles, query insights | parse end, `on_execute` end (added from start), subgraph HTTP, `set_supergraph` | parse-time `operation()`, `root_mut().set_null()`, fast `Supergraph`, `cache_id()`, public-schema view |

None of them implements `on_query_plan`.

## What this doesn't change

- The other gate fallbacks (coprocessor, demand control, authorization, introspection,
  `@defer`, subscriptions, alias limits, subgraph APQ, WebSocket subgraphs) are separate work.
  Because introspection falls back, a plugin that edits introspection results keeps running on
  the regular pipeline.
- Usage reporting and the Hive hash still need the graphql-tools document. The router builds it
  only when that's turned on, as today.

## Example plugins affected by step 2

| Plugin | Uses | Moves to |
|---|---|---|
| `root_field_limit` | `with_validation_rule`, `filtered_operation_for_plan`, `SelectionItem` | `with_rule` + `OperationView::fields()` |
| `response_cache` | `query_plan` as the key, `new_ast` | `operation().cache_key()`, `schema()` |
| `usage_reporting` | `operation_for_plan.to_string()` / `.name` | `operation().print()` / `.name()` |
| `replace_schema` | `Document`, `Supergraph::from_document`, `planner` | `Supergraph::filter` / `from_sdl` |
| `subgraph_response_cache`, `multipart` | `execution_request.query` / `.variables` | `query()` / `variables()` |
| `progressive_override_launchdarkly` | `on_query_plan` + request context | unchanged (call order only) |
