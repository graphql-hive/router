use std::hash::{Hash, Hasher};
use std::sync::Arc;

use crate::executor::execution::plan::CoerceVariablesPayload;
use crate::executor::hooks::on_graphql_params::GraphQLParams;
use crate::executor::hooks::on_supergraph_load::SupergraphSnapshot;
use crate::executor::variables::{ValidationOptions, VariableDefinition};
use crate::query_planner::planner::doc::{Dir, Doc, Op, OpKind, Parsed, Range, Sel, Value};
use crate::query_planner::planner::extract::{dropped_operations, extract};
use crate::query_planner::state::supergraph_state::OperationKind;
use crate::telemetry::traces::spans::graphql::GraphQLSpanOperationIdentity;
use xxhash_rust::xxh3::Xxh3;

use crate::cache_state::{CacheHitMiss, EntryResultHitMissExt};
use crate::pipeline::error::PipelineError;
use crate::pipeline::parser::GraphQLParserPayload;
use crate::schema_state::{RouterSupergraphRuntime, SchemaState};

/// Why the request's operation can't be picked out of its document
#[derive(Debug, thiserror::Error)]
pub enum NormalizationError {
    #[error("Multiple operations found matching the criteria.")]
    MultipleMatchingOperationsFound,

    #[error("Specified operation '{operation_name}' not found.")]
    SpecifiedOperationNotFound { operation_name: String },

    #[error("An operation was expected, but none were present.")]
    OperationNotFound,

    // validation lets `mutation { __typename }` through on a schema with no mutations
    #[error("Type for operation kind '{kind}' not found.")]
    TypeForOperationNotFound { kind: &'static str },
}

/// What the later stages need to know about the operation a request runs, worked out once per
/// operation off the client's parse
#[derive(Debug, Clone)]
pub struct GraphQLNormalizationPayload {
    /// The client's text parsed: the planner, authorization, demand control and plugins read
    /// the operation from it
    pub parsed: Arc<Parsed>,
    /// Picks the operation in a document with more than one
    pub operation_name: Option<String>,
    pub operation_kind: OperationKind,
    pub root_type_name: String,
    /// The text and the operation picked from it, for request dedupe
    pub normalized_operation_hash: u64,
    pub operation_identity: OperationIdentity,
    /// What coercion checks the request's variables against. The hard-coded arguments
    /// `rewritten_document` has as variables come last, with their values.
    pub variable_definitions: Arc<[VariableDefinition]>,
    /// Whether some `@defer` in the operation can be turned on by the variables. Always false
    /// when `@defer` support is off in the config.
    pub may_defer: bool,
    /// Which variable values turn a `@defer` on, see `defer_enabled_for`. It's empty when
    /// `may_defer` is false.
    pub defer_guards: DeferGuards,
    /// Whether the operation selects `__schema` or `__type` at its root
    pub has_introspection: bool,
    /// Whether the operation selects `__schema` or `__type` anywhere. A field that returns the
    /// query type can select them deep inside the operation. The introspection policy applies
    /// whenever this is true.
    pub introspects: bool,
    /// The text the planner plans when `query_planner.arguments_to_variables` turned hard-coded
    /// arguments into variables. It's `None` when nothing was rewritten, and then the planner
    /// plans the client's text.
    pub rewritten_document: Option<Arc<Parsed>>,
}

impl GraphQLNormalizationPayload {
    /// Whether a `@defer` is on with these variables: its `if:` isn't false, under no
    /// `@skip`/`@include` that leaves it out
    pub fn defer_enabled_for(&self, variables: &CoerceVariablesPayload) -> bool {
        self.defer_guards.any_holds(self.doc(), variables)
    }

    pub fn doc(&self) -> &Doc<'_> {
        self.parsed.doc()
    }

    /// What the planner plans: the client's text, or it with hard-coded arguments as variables
    pub fn planner_document(&self) -> &Arc<Parsed> {
        self.rewritten_document.as_ref().unwrap_or(&self.parsed)
    }

    /// The client's fields at `rejected` (indexes into its parse) as indexes into
    /// `planner_document()`. That text drops the other operations, so a field after one moves
    /// up; the rest keep their order.
    pub fn remap_rejected_fields<'r>(&self, rejected: &'r [u32]) -> std::borrow::Cow<'r, [u32]> {
        let doc = self.doc();
        if self.rewritten_document.is_none() || rejected.is_empty() || doc.ops.len() < 2 {
            return rejected.into();
        }
        // The filter gives us field indexes in order. Fields inside a definition are
        // children first, but a whole definition is always one run of indexes.
        let last = doc.fields[*rejected.last().unwrap() as usize].pos;
        let mut rest = rejected;
        let mut mapped = Vec::new();
        let mut field = 0;
        let mut removed = 0;
        for (start, end) in dropped_operations(doc, self.op()) {
            if start > last {
                break;
            }
            while field < doc.fields.len() && doc.fields[field].pos < start {
                field += 1;
            }
            let first = field;
            while field < doc.fields.len() && doc.fields[field].pos < end {
                field += 1;
            }
            if first == field {
                continue;
            }
            while let Some((&i, tail)) = rest.split_first() {
                if i >= field as u32 {
                    break;
                }
                if i < first as u32 {
                    mapped.push(i - removed);
                }
                rest = tail;
            }
            removed += (field - first) as u32;
        }
        if removed == 0 {
            return rejected.into();
        }
        mapped.extend(rest.iter().map(|i| i - removed));
        mapped.into()
    }

    /// The operation the request runs; there's always one, picking it is checked up front
    pub fn op(&self) -> &Op<'_> {
        select_operation(self.doc(), self.operation_name.as_deref())
            .expect("the operation was picked once")
    }
}

#[derive(Debug, Clone)]
pub struct OperationIdentity {
    pub name: Option<String>,
    pub operation_type: OperationKind,
    /// Hash of the original document sent to the router, by the client.
    pub client_document_hash: String,
}

impl<'a> From<&'a OperationIdentity> for GraphQLSpanOperationIdentity<'a> {
    fn from(op_id: &'a OperationIdentity) -> Self {
        GraphQLSpanOperationIdentity {
            name: op_id.name.as_deref(),
            operation_type: op_id.operation_type.as_str(),
            client_document_hash: &op_id.client_document_hash,
        }
    }
}

#[inline]
pub async fn normalize_request_with_cache(
    supergraph: &SupergraphSnapshot,
    runtime: &RouterSupergraphRuntime,
    schema_state: &SchemaState,
    graphql_params: &GraphQLParams,
    parser_payload: &GraphQLParserPayload,
    validation_options: ValidationOptions,
) -> Result<Arc<GraphQLNormalizationPayload>, PipelineError> {
    let metrics = &schema_state.telemetry_context.metrics;
    let normalize_cache_capture = metrics.cache.normalize.capture_request();
    {
        let cache_key = match &graphql_params.operation_name {
            Some(operation_name) => {
                let mut hasher = Xxh3::new();
                parser_payload.parsed.text().hash(&mut hasher);
                operation_name.hash(&mut hasher);
                hasher.finish()
            }
            None => parser_payload.cache_key,
        };

        runtime
            .normalize_cache
            .entry(cache_key)
            .or_try_insert_with::<_, NormalizationError>(async {
                summarize(
                    supergraph,
                    graphql_params,
                    parser_payload,
                    cache_key,
                    validation_options,
                )
                .map(Arc::new)
            })
            .await
            .map_err(PipelineError::from)
            .into_result_with_hit_miss(|hit_miss| match hit_miss {
                CacheHitMiss::Hit => normalize_cache_capture.finish_hit(),
                CacheHitMiss::Miss | CacheHitMiss::Error => normalize_cache_capture.finish_miss(),
            })
    }
}

fn summarize(
    supergraph: &SupergraphSnapshot,
    graphql_params: &GraphQLParams,
    parser_payload: &GraphQLParserPayload,
    cache_key: u64,
    validation_options: ValidationOptions,
) -> Result<GraphQLNormalizationPayload, NormalizationError> {
    let parsed = &parser_payload.parsed;
    let doc = parsed.doc();
    let name = graphql_params.operation_name.as_deref();
    let op = select_operation(doc, name)?;
    let operation_kind = match op.kind {
        OpKind::Shorthand | OpKind::Query => OperationKind::Query,
        OpKind::Mutation => OperationKind::Mutation,
        OpKind::Subscription => OperationKind::Subscription,
    };
    let root_type_name = supergraph
        .schemas()
        .supergraph_state
        .root_type_name(Some(&operation_kind))
        .map_err(|_| NormalizationError::TypeForOperationNotFound {
            kind: operation_kind.as_str(),
        })?
        .to_string();
    let defer_guards = if supergraph.options.query_planner.defer {
        DeferGuards::of(doc, op)
    } else {
        DeferGuards::default()
    };
    let has_introspection = finds_introspection(doc, op.set, Depth::Root);
    // The deep walk only runs when the document names an introspection field somewhere.
    let introspects = has_introspection
        || (doc
            .fields
            .iter()
            .any(|f| matches!(f.name, "__schema" | "__type"))
            && finds_introspection(doc, op.set, Depth::Anywhere));
    let extracted = supergraph
        .options
        .query_planner
        .arguments_to_variables
        .then(|| extract(doc, op, &root_type_name, &supergraph.schemas().supergraph_state))
        .flatten()
        .and_then(|extracted| match Parsed::new(extracted.text.into()) {
            Ok(parsed) => Some((parsed, extracted.arguments)),
            // The router's own rewrite produced text that doesn't parse. That's a bug, but
            // the client's text still plans and runs, so it falls back to that.
            Err(_) => {
                tracing::error!(text = %parsed.text(), "arguments_to_variables wrote text that doesn't parse");
                None
            }
        });
    let (planned, extracted) = match extracted {
        Some((planned, arguments)) => (Some(Arc::new(planned)), arguments),
        None => (None, Vec::new()),
    };
    let variables_doc = planned.as_ref().map_or(doc, |planned| planned.doc());
    let metadata = &supergraph.schemas().metadata;
    // `validation_options` comes from the router config, fixed for the process, so the values
    // checked here stay valid for as long as this payload is cached
    let mut variable_definitions =
        VariableDefinition::of_doc(variables_doc, name, metadata, validation_options);
    // extraction adds its variables after the client's, in this order
    let first = variable_definitions.len() - extracted.len();
    for (definition, extracted) in variable_definitions[first..].iter_mut().zip(extracted) {
        debug_assert_eq!(definition.name, extracted.name);
        definition.fix(
            extracted.argument,
            extracted.value,
            metadata,
            validation_options,
        );
    }
    Ok(GraphQLNormalizationPayload {
        operation_name: name.map(str::to_string),
        operation_kind: operation_kind.clone(),
        root_type_name,
        normalized_operation_hash: cache_key,
        operation_identity: OperationIdentity {
            name: name.or(op.name).map(str::to_string),
            operation_type: operation_kind,
            client_document_hash: parser_payload.cache_key_string.clone(),
        },
        variable_definitions: variable_definitions.into(),
        may_defer: !defer_guards.is_empty(),
        defer_guards,
        has_introspection,
        introspects,
        rewritten_document: planned,
        parsed: parsed.clone(),
    })
}

/// The operation `name` picks, or the only one there is (`Doc::operation`)
fn select_operation<'d>(
    doc: &'d Doc<'d>,
    name: Option<&str>,
) -> Result<&'d Op<'d>, NormalizationError> {
    doc.operation(name).ok_or_else(|| match name {
        Some(wanted) => NormalizationError::SpecifiedOperationNotFound {
            operation_name: wanted.to_string(),
        },
        None if doc.ops.is_empty() => NormalizationError::OperationNotFound,
        None => NormalizationError::MultipleMatchingOperationsFound,
    })
}

/// How deep `finds_introspection` looks
#[derive(Clone, Copy)]
enum Depth {
    /// Only the operation's root fields, including the ones inside fragments at the root
    Root,
    /// Every field, at any depth
    Anywhere,
}

/// Whether a `__schema` or `__type` field that may run sits under `set`. A field that a
/// literal `@skip(if: true)` or `@include(if: false)` turns off never runs, so it doesn't count.
fn finds_introspection(doc: &Doc<'_>, set: Range, depth: Depth) -> bool {
    IntrospectionSearch {
        doc,
        depth,
        visited_fragments: Vec::new(),
    }
    .in_set(set)
}

/// One search for an introspection field. Each fragment is walked once, the first time it's
/// spread.
struct IntrospectionSearch<'d> {
    doc: &'d Doc<'d>,
    depth: Depth,
    visited_fragments: Vec<&'d str>,
}

impl<'d> IntrospectionSearch<'d> {
    fn in_set(&mut self, set: Range) -> bool {
        let doc = self.doc;
        doc.set(set).iter().any(|&sel| self.in_selection(sel))
    }

    fn in_selection(&mut self, sel: Sel) -> bool {
        let doc = self.doc;
        if !may_execute(doc, doc.sel_dirs(sel)) {
            return false;
        }
        let inner = match sel {
            Sel::Field(i) => {
                let field = &doc.fields[i as usize];
                if matches!(field.name, "__schema" | "__type") {
                    return true;
                }
                match self.depth {
                    Depth::Root => return false,
                    Depth::Anywhere => field.set,
                }
            }
            Sel::Inline(i) => doc.inlines[i as usize].set,
            Sel::Spread(i) => {
                let name = doc.spreads[i as usize].name;
                if self.visited_fragments.contains(&name) {
                    return false;
                }
                self.visited_fragments.push(name);
                let Some(fragment) = doc.frags.iter().rfind(|f| f.name == name) else {
                    return false;
                };
                fragment.set
            }
        };
        self.in_set(inner)
    }
}

/// Whether a selection with these directives may run. A literal `@skip(if: true)` or
/// `@include(if: false)` turns it off for every request, while a variable may turn it on.
fn may_execute(doc: &Doc<'_>, dirs: &[Dir<'_>]) -> bool {
    dirs.iter().all(|dir| match dir.name {
        "skip" => literal_if(doc, dir) != Some(true),
        "include" => literal_if(doc, dir) != Some(false),
        _ => true,
    })
}

/// Which variable values turn a `@defer` on. It's worked out once per operation, without the
/// variable values, so the operation's cached summary fits every request. A `@defer` is on
/// when every guard of one of `terms` holds. A `@defer` that's on whatever the variables say
/// gives an empty term, which always holds.
#[derive(Debug, Clone, Default)]
pub struct DeferGuards {
    terms: Vec<Vec<Guard>>,
}

/// An `if: $v` argument that has to hold for a `@defer` to be on
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Guard {
    /// The argument's index in the document's arguments
    arg: u32,
    expect: Expect,
}

/// What a guard expects of its variable
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Expect {
    /// `@skip(if: $v)`: the selection runs unless `$v` is true
    SkipNotTrue,
    /// `@include(if: $v)`: the selection runs only when `$v` is true. Null and a missing
    /// variable leave it out.
    IncludeTrue,
    /// `@defer(if: $v)`: the fragment is deferred unless `$v` is false
    DeferNotFalse,
}

impl Expect {
    fn holds(self, value: Option<bool>) -> bool {
        match self {
            Expect::SkipNotTrue => value != Some(true),
            Expect::IncludeTrue => value == Some(true),
            Expect::DeferNotFalse => value != Some(false),
        }
    }
}

impl DeferGuards {
    fn of(doc: &Doc<'_>, op: &Op<'_>) -> Self {
        let mut fragments = std::collections::HashMap::new();
        DeferGuards {
            terms: guards_in(doc, op.set, &mut fragments),
        }
    }

    /// No `@defer` in the operation can ever be on
    fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    fn any_holds(&self, doc: &Doc<'_>, variables: &CoerceVariablesPayload) -> bool {
        let holds = |guard: &Guard| {
            let Value::Var(v) = doc.args[guard.arg as usize].value else {
                return true;
            };
            let value = variables
                .variable(v)
                .and_then(sonic_rs::JsonValueTrait::as_bool);
            guard.expect.holds(value)
        };
        self.terms.iter().any(|term| term.iter().all(holds))
    }
}

/// The `DeferGuards` terms of the `@defer`s under `set`. A fragment's terms are worked out once,
/// however many times it's spread.
fn guards_in<'d>(
    doc: &'d Doc<'d>,
    set: Range,
    fragments: &mut std::collections::HashMap<&'d str, Vec<Vec<Guard>>>,
) -> Vec<Vec<Guard>> {
    let mut terms = Vec::new();
    for &sel in doc.set(set) {
        let dirs = doc.sel_dirs(sel);
        // The `@skip` and `@include` guards the selection runs under. A literal that turns it
        // off means it never runs.
        let mut guards = Vec::new();
        let runs = dirs
            .iter()
            .filter(|dir| dir.name != "defer")
            .all(|dir| push_guard(doc, dir, &mut guards));
        if !runs {
            continue;
        }
        if !matches!(sel, Sel::Field(_)) {
            for dir in dirs.iter().filter(|dir| dir.name == "defer") {
                let mut term = guards.clone();
                if push_guard(doc, dir, &mut term) {
                    add_term(&mut terms, term);
                }
            }
        }
        let inner = match sel {
            Sel::Field(i) => guards_in(doc, doc.fields[i as usize].set, fragments),
            Sel::Inline(i) => guards_in(doc, doc.inlines[i as usize].set, fragments),
            Sel::Spread(i) => fragment_guards(doc, doc.spreads[i as usize].name, fragments),
        };
        for mut term in inner {
            term.extend_from_slice(&guards);
            add_term(&mut terms, term);
        }
    }
    terms
}

fn fragment_guards<'d>(
    doc: &'d Doc<'d>,
    name: &'d str,
    fragments: &mut std::collections::HashMap<&'d str, Vec<Vec<Guard>>>,
) -> Vec<Vec<Guard>> {
    if let Some(terms) = fragments.get(name) {
        return terms.clone();
    }
    // Validation rejects fragment cycles. This only keeps the walk finite.
    fragments.insert(name, Vec::new());
    let Some(fragment) = doc.frags.iter().rfind(|f| f.name == name) else {
        return Vec::new();
    };
    let terms = guards_in(doc, fragment.set, fragments);
    fragments.insert(name, terms.clone());
    terms
}

/// Pushes the guard that `dir`'s `if:` argument adds onto `out`. Returns false when the
/// argument is a literal that turns the selection off: `@skip(if: true)`,
/// `@include(if: false)` or `@defer(if: false)`.
fn push_guard(doc: &Doc<'_>, dir: &Dir<'_>, out: &mut Vec<Guard>) -> bool {
    let expect = match dir.name {
        "skip" => Expect::SkipNotTrue,
        "include" => Expect::IncludeTrue,
        "defer" => Expect::DeferNotFalse,
        _ => return true,
    };
    let (start, _) = dir.args;
    let Some(n) = doc.args(dir.args).iter().position(|a| a.name == "if") else {
        return true;
    };
    match doc.args[start as usize + n].value {
        Value::Var(_) => {
            out.push(Guard {
                arg: start + n as u32,
                expect,
            });
            true
        }
        Value::Bool(b) => expect.holds(Some(b)),
        _ => true,
    }
}

/// Adds `term` to `terms`, unless another term already covers it. A term that holds whenever
/// a shorter one does adds nothing.
fn add_term(terms: &mut Vec<Vec<Guard>>, mut term: Vec<Guard>) {
    term.sort_unstable();
    term.dedup();
    let covers = |small: &[Guard], big: &[Guard]| small.iter().all(|c| big.contains(c));
    if terms.iter().any(|t| covers(t, &term)) {
        return;
    }
    terms.retain(|t| !covers(&term, t));
    terms.push(term);
}

fn literal_if(doc: &Doc<'_>, dir: &Dir<'_>) -> Option<bool> {
    match doc
        .args(dir.args)
        .iter()
        .find(|arg| arg.name == "if")?
        .value
    {
        Value::Bool(value) => Some(value),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remap_rejected_fields_borrows_unchanged_indexes() {
        let payload = |text: &str| {
            GraphQLNormalizationPayload {
            parsed: Arc::new(Parsed::new(text.into()).unwrap()),
            operation_name: Some("Chosen".into()),
            operation_kind: OperationKind::Query,
            root_type_name: "Query".into(),
            normalized_operation_hash: 0,
            operation_identity: OperationIdentity {
                name: None,
                operation_type: OperationKind::Query,
                client_document_hash: String::new(),
            },
            variable_definitions: Arc::default(),
            may_defer: false,
            defer_guards: DeferGuards::default(),
            has_introspection: false,
            introspects: false,
            rewritten_document: Some(Arc::new(Parsed::new("query Chosen($v:Int){ public(n:$v) secret ...F } fragment F on Query { hidden }".into()).unwrap())),
        }
        };
        let first = payload("query Chosen { public(n:1) secret ...F } fragment F on Query { hidden } query Other { ping }");
        assert!(matches!(
            first.remap_rejected_fields(&[1, 2]),
            std::borrow::Cow::Borrowed(_)
        ));
        let moved = payload("query A { a { b } } query Chosen { public(n:1) secret ...F } query Other { ping } fragment F on Query { hidden }");
        assert_eq!(&*moved.remap_rejected_fields(&[0, 3, 4, 5]), &[1, 2]);
    }

    fn may_defer(text: &str) -> bool {
        let doc = crate::query_planner::planner::doc::parse(text).unwrap();
        let op = select_operation(&doc, None).unwrap();
        !DeferGuards::of(&doc, op).is_empty()
    }

    fn defer_on(text: &str, vars: &str) -> bool {
        let doc = crate::query_planner::planner::doc::parse(text).unwrap();
        let op = select_operation(&doc, None).unwrap();
        let variables = CoerceVariablesPayload {
            variables_map: Some(sonic_rs::from_str(vars).unwrap()),
        };
        DeferGuards::of(&doc, op).any_holds(&doc, &variables)
    }

    #[test]
    fn finds_defer_through_fragments_but_not_a_literal_false() {
        assert!(may_defer(
            "{ a { ...F } } fragment F on A { ... @defer { b } }"
        ));
        assert!(may_defer("{ a { ...F @defer } } fragment F on A { b }"));
        assert!(may_defer(
            "query($v: Boolean) { a { ... @defer(if: $v) { b } } }"
        ));
        assert!(!may_defer("{ a { ... @defer(if: false) { b } } }"));
        assert!(!may_defer("{ a @skip(if: true) { ... @defer { b } } }"));
        assert!(!may_defer(
            "{ a { ...F @include(if: false) } } fragment F on A { ... @defer { b } }"
        ));
        assert!(may_defer(
            "query($v: Boolean!) { a @skip(if: $v) { ... @defer { b } } }"
        ));
        assert!(!may_defer("{ a { ... { b } } }"));
    }

    // A `@defer` with no `if:` (or `if: true`) under no `@skip` or `@include` is on for every
    // request. The guards hold for it whatever the variables are, so a client that can't take
    // parts is refused by `defer_enabled_for` alone.
    #[test]
    fn unconditional_defer_holds_for_any_variables() {
        let operations = [
            "query($v: Boolean) { a { ... @defer { b } } }",
            "query($v: Boolean) { a { ... @defer(if: true) { b } } }",
            "query($v: Boolean) { a { ...F @defer } } fragment F on A { b }",
            "query($v: Boolean) { a { ...F } } fragment F on A { ... @defer { b } }",
            "query($v: Boolean) { a { ... @defer(if: $v) { b } ... @defer { c } } }",
            "query($v: Boolean) { a { ...F ...F @include(if: $v) } } fragment F on A { ... @defer { b } }",
        ];
        for operation in operations {
            for vars in [
                r#"{}"#,
                r#"{"v": false}"#,
                r#"{"v": true}"#,
                r#"{"v": null}"#,
            ] {
                assert!(defer_on(operation, vars), "{operation} with {vars}");
            }
        }
    }

    // worked out once without the values, read per request with them
    #[test]
    fn defer_guards_read_the_variables() {
        let on = defer_on;
        let q = "query($d: Boolean, $s: Boolean, $i: Boolean) { a @skip(if: $s) { ...F @include(if: $i) } } fragment F on A { ... @defer(if: $d) { b } }";
        assert!(on(q, r#"{"i": true}"#));
        assert!(on(q, r#"{"i": true, "d": null, "s": false}"#));
        assert!(!on(q, r#"{"i": true, "d": false}"#));
        assert!(!on(q, r#"{"i": true, "s": true}"#));
        assert!(!on(q, r#"{"i": null}"#));
        assert!(!on(q, r#"{}"#));
        // the same fragment under another guard is another way on
        let q = "query($d: Boolean!, $i: Boolean!) { a { ...F @include(if: $i) ...F } } fragment F on A { ... @defer(if: $d) { b } }";
        assert!(on(q, r#"{"i": false, "d": true}"#));
        assert!(!on(q, r#"{"i": true, "d": false}"#));
        // literals: off for good, or no check at all
        assert!(!on("{ a @skip(if: true) { ... @defer { b } } }", "{}"));
        assert!(!on("{ a { ... @defer(if: false) { b } } }", "{}"));
        assert!(on(
            "{ a @include(if: true) { ... @defer(if: true) { b } } }",
            "{}"
        ));
        assert!(on(
            "query($v: Boolean!) { a { ... @defer(if: false) { ... @defer(if: $v) { b } } } }",
            r#"{"v": true}"#
        ));
    }

    #[test]
    fn finds_introspection_at_the_root() {
        let at_root = |text: &str| {
            let doc = crate::query_planner::planner::doc::parse(text).unwrap();
            let op = select_operation(&doc, None).unwrap();
            finds_introspection(&doc, op.set, Depth::Root)
        };
        assert!(at_root(
            "{ __typename ...F } fragment F on Query { __schema { types { name } } }"
        ));
        assert!(!at_root(
            "{ __typename __schema @skip(if: true) { types { name } } }"
        ));
        // A variable may turn it on.
        assert!(at_root(
            "query($v: Boolean!) { me { id } __type(name: \"X\") @include(if: $v) { name } }"
        ));
        // Deeper than the root doesn't count.
        assert!(!at_root("{ me { q { __schema { types { name } } } } }"));
    }

    // only the operation that runs counts, not another one or a field a literal turns off
    #[test]
    fn introspection_only_in_what_runs() {
        let introspects = |text: &str, name: Option<&str>| {
            let doc = crate::query_planner::planner::doc::parse(text).unwrap();
            let op = select_operation(&doc, name).unwrap();
            finds_introspection(&doc, op.set, Depth::Anywhere)
        };
        assert!(!introspects(
            "query A { me { id } } query B { __schema { queryType { name } } }",
            Some("A")
        ));
        assert!(!introspects(
            "{ me { id } __schema @skip(if: true) { types { name } } }",
            None
        ));
        assert!(introspects(
            "{ me { ...F } } fragment F on User { q { __type(name: \"X\") { name } } }",
            None
        ));
        assert!(introspects(
            "query($v: Boolean!) { __schema @include(if: $v) { types { name } } }",
            None
        ));
    }

    #[test]
    fn picks_the_operation() {
        let doc = crate::query_planner::planner::doc::parse("query A { a } query B { b }").unwrap();
        assert_eq!(select_operation(&doc, Some("B")).unwrap().name, Some("B"));
        assert!(matches!(
            select_operation(&doc, None),
            Err(NormalizationError::MultipleMatchingOperationsFound)
        ));
        assert!(matches!(
            select_operation(&doc, Some("C")),
            Err(NormalizationError::SpecifiedOperationNotFound { .. })
        ));
    }
}
