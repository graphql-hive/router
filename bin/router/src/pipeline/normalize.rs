use crate::fast_exec::program::defers_when;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use crate::executor::execution::plan::CoerceVariablesPayload;
use crate::executor::hooks::on_graphql_params::GraphQLParams;
use crate::executor::hooks::on_supergraph_load::SupergraphSnapshot;
use crate::executor::variables::VariableDefinition;
use crate::query_planner::planner::doc::{Dir, Doc, Op, OpKind, Parsed, Range, Sel, Value};
use crate::query_planner::planner::extract::{dropped_operations, extract, ExtractedArgument};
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
    /// What coercion checks the request's variables against
    pub variable_definitions: Arc<[VariableDefinition]>,
    /// A `@defer` the variables can turn on, with `@defer` support on
    pub may_defer: bool,
    /// A `@defer` that's on whatever the variables say: a client that can't take parts is
    /// refused before anything runs
    pub has_unconditional_defer: bool,
    /// When the variables turn a `@defer` on (`defer_enabled_for`), with `may_defer`
    pub defer_guards: DeferGuards,
    /// `__schema` or `__type` at the root
    pub has_introspection: bool,
    /// `__schema` or `__type` anywhere (a field returning the query type has them too): the
    /// introspection policy applies
    pub introspects: bool,
    /// The text the planner plans when hard-coded arguments became variables
    /// (`query_planner.arguments_to_variables`), else `None`: it plans the client's
    pub rewritten_document: Option<Arc<Parsed>>,
    /// The values of those variables, put into the request's variables before coercion
    pub extracted_arguments: Arc<[ExtractedArgument]>,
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
) -> Result<Arc<GraphQLNormalizationPayload>, PipelineError> {
    let metrics = &schema_state.telemetry_context.metrics;
    let normalize_cache_capture = metrics.cache.normalize.capture_request();
    // ponytail: no span of its own, a cache hit costs a lookup; a miss walks the operation once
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
                summarize(supergraph, graphql_params, parser_payload, cache_key).map(Arc::new)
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
    let mut walk = SelectionWalker {
        doc,
        visited_fragments: Vec::new(),
    };
    let has_defer = supergraph.options.query_planner.defer && walk.defers(op.set);
    walk.visited_fragments.clear();
    let defers_surely = has_defer && walk.has_unconditional_defer(op.set);
    walk.visited_fragments.clear();
    let defer_guards = if has_defer {
        DeferGuards::of(doc, op)
    } else {
        DeferGuards::default()
    };
    let mut root = RootFields::default();
    walk.collect_root_field_kinds(op.set, &mut root);
    let extracted = supergraph
        .options
        .query_planner
        .arguments_to_variables
        .then(|| extract(doc, op, &root_type_name, &supergraph.schemas().supergraph_state))
        .flatten()
        .and_then(|extracted| match Parsed::new(extracted.text.into()) {
            Ok(parsed) => Some((parsed, extracted.arguments)),
            // our own rewrite is broken: plan what the client sent, it still works
            Err(_) => {
                tracing::error!(text = %parsed.text(), "arguments_to_variables wrote text that doesn't parse");
                None
            }
        });
    let (planned, extracted) = match extracted {
        Some((planned, arguments)) => (Some(Arc::new(planned)), arguments.into()),
        None => (None, Arc::default()),
    };
    let variables_doc = planned.as_ref().map_or(doc, |planned| planned.doc());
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
        variable_definitions: VariableDefinition::of_doc(variables_doc, name).into(),
        may_defer: has_defer,
        has_unconditional_defer: defers_surely,
        defer_guards,
        has_introspection: root.introspection,
        // the walk only when the document names them somewhere
        introspects: root.introspection
            || doc
                .fields
                .iter()
                .any(|f| matches!(f.name, "__schema" | "__type"))
                && {
                    walk.visited_fragments.clear();
                    walk.introspects(op.set)
                },
        extracted_arguments: extracted,
        rewritten_document: planned,
        parsed: parsed.clone(),
    })
}

/// The operation `name` picks, or the only one there is
fn select_operation<'d>(
    doc: &'d Doc<'d>,
    name: Option<&str>,
) -> Result<&'d Op<'d>, NormalizationError> {
    if let Some(wanted) = name {
        return doc
            .ops
            .iter()
            .find(|op| op.name == Some(wanted))
            .ok_or_else(|| NormalizationError::SpecifiedOperationNotFound {
                operation_name: wanted.to_string(),
            });
    }
    match doc.ops.as_slice() {
        [op] => Ok(op),
        [] => Err(NormalizationError::OperationNotFound),
        _ => Err(NormalizationError::MultipleMatchingOperationsFound),
    }
}

#[derive(Default)]
struct RootFields {
    /// a field some subgraph resolves
    subgraph: bool,
    introspection: bool,
}

/// Walks selections through their fragments, each fragment once
struct SelectionWalker<'d> {
    doc: &'d Doc<'d>,
    visited_fragments: Vec<&'d str>,
}

impl<'d> SelectionWalker<'d> {
    /// A selection's inner selections: an inline fragment's, or the fragment a spread names the
    /// first time it's met
    fn fragment_selection_set(&mut self, sel: Sel) -> Option<Range> {
        match sel {
            Sel::Field(_) => None,
            Sel::Inline(i) => Some(self.doc.inlines[i as usize].set),
            Sel::Spread(i) => {
                let name = self.doc.spreads[i as usize].name;
                if self.visited_fragments.contains(&name) {
                    return None;
                }
                self.visited_fragments.push(name);
                self.doc
                    .frags
                    .iter()
                    .rfind(|f| f.name == name)
                    .map(|f| f.set)
            }
        }
    }

    fn defers(&mut self, set: Range) -> bool {
        self.doc.set(set).iter().any(|&sel| {
            // a `@defer` under `@skip(if: true)` never runs
            if !self.may_execute(self.doc.sel_dirs(sel)) {
                return false;
            }
            let deferred = !matches!(sel, Sel::Field(_))
                && self
                    .doc
                    .sel_dirs(sel)
                    .iter()
                    .any(|dir| dir.name == "defer" && defers_when(self.if_value(dir)));
            let inner = match sel {
                Sel::Field(i) => Some(self.doc.fields[i as usize].set),
                _ => self.fragment_selection_set(sel),
            };
            deferred || inner.is_some_and(|set| self.defers(set))
        })
    }

    /// A `@defer` without `if:` (or `if: true`), under no `@skip`/`@include`: it's deferred
    /// whatever the variables say
    fn has_unconditional_defer(&mut self, set: Range) -> bool {
        self.doc.set(set).iter().any(|&sel| {
            let dirs = self.doc.sel_dirs(sel);
            if dirs.iter().any(|d| d.name == "skip" || d.name == "include") {
                return false;
            }
            let deferred = !matches!(sel, Sel::Field(_))
                && dirs.iter().any(|dir| {
                    let has_if = self.doc.args(dir.args).iter().any(|a| a.name == "if");
                    dir.name == "defer" && (!has_if || literal_if(self.doc, dir) == Some(true))
                });
            let inner = match sel {
                Sel::Field(i) => Some(self.doc.fields[i as usize].set),
                _ => self.fragment_selection_set(sel),
            };
            deferred || inner.is_some_and(|set| self.has_unconditional_defer(set))
        })
    }

    /// `__schema` or `__type` anywhere under `set` that may run: a field returning the query
    /// type has them too
    fn introspects(&mut self, set: Range) -> bool {
        self.doc.set(set).iter().any(|&sel| {
            if !self.may_execute(self.doc.sel_dirs(sel)) {
                return false;
            }
            let inner = match sel {
                Sel::Field(i) => {
                    let field = &self.doc.fields[i as usize];
                    if matches!(field.name, "__schema" | "__type") {
                        return true;
                    }
                    Some(field.set)
                }
                _ => self.fragment_selection_set(sel),
            };
            inner.is_some_and(|set| self.introspects(set))
        })
    }

    fn collect_root_field_kinds(&mut self, set: Range, out: &mut RootFields) {
        for &sel in self.doc.set(set) {
            if !self.may_execute(self.doc.sel_dirs(sel)) {
                continue;
            }
            if let Sel::Field(i) = sel {
                match self.doc.fields[i as usize].name {
                    "__typename" => {}
                    "__schema" | "__type" => out.introspection = true,
                    _ => out.subgraph = true,
                }
                continue;
            }
            if let Some(inner) = self.fragment_selection_set(sel) {
                self.collect_root_field_kinds(inner, out);
            }
        }
    }

    /// `@skip(if: true)` and `@include(if: false)` written as literals turn a selection off for
    /// every request; a variable may turn it on
    fn may_execute(&self, dirs: &[Dir<'_>]) -> bool {
        dirs.iter().all(|dir| match dir.name {
            "skip" => self.if_value(dir) != Some(true),
            "include" => self.if_value(dir) != Some(false),
            _ => true,
        })
    }

    /// `if:` as written
    fn if_value(&self, dir: &Dir<'_>) -> Option<bool> {
        literal_if(self.doc, dir)
    }
}

/// When the variables turn a `@defer` on, worked out once per operation: it's on when every
/// check of one of `terms` holds. Never a variable's value, so the operation's cached summary
/// fits every request.
#[derive(Debug, Clone, Default)]
pub struct DeferGuards {
    terms: Vec<Vec<IfCheck>>,
}

/// An `if: $v` that must hold: (the argument's index in the document's args, what it wants)
type IfCheck = (u32, IfWants);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum IfWants {
    /// `@skip(if: $v)`: runs unless `$v` is true
    NotTrue,
    /// `@include(if: $v)`: runs only when `$v` is true (null and unbound leave it out)
    True,
    /// `@defer(if: $v)`: deferred unless `$v` is false
    NotFalse,
}

impl DeferGuards {
    fn of(doc: &Doc<'_>, op: &Op<'_>) -> Self {
        let mut fragments = std::collections::HashMap::new();
        DeferGuards {
            terms: guards_in(doc, op.set, &mut fragments),
        }
    }

    fn any_holds(&self, doc: &Doc<'_>, variables: &CoerceVariablesPayload) -> bool {
        let holds = |&(arg, wants): &IfCheck| {
            let Value::Var(v) = doc.args[arg as usize].value else {
                return true;
            };
            let value = variables
                .variable(v)
                .and_then(sonic_rs::JsonValueTrait::as_bool);
            match wants {
                IfWants::NotTrue => value != Some(true),
                IfWants::True => value == Some(true),
                IfWants::NotFalse => value != Some(false),
            }
        };
        self.terms.iter().any(|term| term.iter().all(holds))
    }
}

/// The `DeferGuards` terms of the `@defer`s under `set`. A fragment's are worked out once,
/// wherever it's spread.
fn guards_in<'d>(
    doc: &'d Doc<'d>,
    set: Range,
    fragments: &mut std::collections::HashMap<&'d str, Vec<Vec<IfCheck>>>,
) -> Vec<Vec<IfCheck>> {
    let mut terms = Vec::new();
    for &sel in doc.set(set) {
        let dirs = doc.sel_dirs(sel);
        // the `@skip`/`@include` checks it runs under; a literal that's off: never runs
        let mut checks = Vec::new();
        let runs = dirs
            .iter()
            .filter(|dir| dir.name != "defer")
            .all(|dir| push_if_check(doc, dir, &mut checks));
        if !runs {
            continue;
        }
        if !matches!(sel, Sel::Field(_)) {
            for dir in dirs.iter().filter(|dir| dir.name == "defer") {
                let mut term = checks.clone();
                if push_if_check(doc, dir, &mut term) {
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
            term.extend_from_slice(&checks);
            add_term(&mut terms, term);
        }
    }
    terms
}

fn fragment_guards<'d>(
    doc: &'d Doc<'d>,
    name: &'d str,
    fragments: &mut std::collections::HashMap<&'d str, Vec<Vec<IfCheck>>>,
) -> Vec<Vec<IfCheck>> {
    if let Some(terms) = fragments.get(name) {
        return terms.clone();
    }
    // (a cycle is caught by validation, this just keeps the walk finite)
    fragments.insert(name, Vec::new());
    let Some(fragment) = doc.frags.iter().rfind(|f| f.name == name) else {
        return Vec::new();
    };
    let terms = guards_in(doc, fragment.set, fragments);
    fragments.insert(name, terms.clone());
    terms
}

/// The check `dir`'s `if:` adds onto `out`; false when it's a literal that turns it off
/// (`@skip(if: true)`, `@include(if: false)`, `@defer(if: false)`)
fn push_if_check(doc: &Doc<'_>, dir: &Dir<'_>, out: &mut Vec<IfCheck>) -> bool {
    let wants = match dir.name {
        "skip" => IfWants::NotTrue,
        "include" => IfWants::True,
        "defer" => IfWants::NotFalse,
        _ => return true,
    };
    let (start, _) = dir.args;
    let Some(n) = doc.args(dir.args).iter().position(|a| a.name == "if") else {
        return true;
    };
    match doc.args[start as usize + n].value {
        Value::Var(_) => {
            out.push((start + n as u32, wants));
            true
        }
        Value::Bool(b) => match wants {
            IfWants::NotTrue => !b,
            IfWants::True => b,
            IfWants::NotFalse => b,
        },
        _ => true,
    }
}

/// `term` into `terms`, leaving out what another term already covers: a term that holds
/// whenever a shorter one does adds nothing
fn add_term(terms: &mut Vec<Vec<IfCheck>>, mut term: Vec<IfCheck>) {
    term.sort_unstable();
    term.dedup();
    let covers = |small: &[IfCheck], big: &[IfCheck]| small.iter().all(|c| big.contains(c));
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
            has_unconditional_defer: false,
            defer_guards: DeferGuards::default(),
            has_introspection: false,
            introspects: false,
            rewritten_document: Some(Arc::new(Parsed::new("query Chosen($v:Int){ public(n:$v) secret ...F } fragment F on Query { hidden }".into()).unwrap())),
            extracted_arguments: Arc::default(),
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

    fn walk(text: &str) -> (bool, RootFields) {
        let doc = crate::query_planner::planner::doc::parse(text).unwrap();
        let op = select_operation(&doc, None).unwrap();
        let mut walk = SelectionWalker {
            doc: &doc,
            visited_fragments: Vec::new(),
        };
        let defers = walk.defers(op.set);
        walk.visited_fragments.clear();
        let mut root = RootFields::default();
        walk.collect_root_field_kinds(op.set, &mut root);
        (defers, root)
    }

    #[test]
    fn finds_defer_through_fragments_but_not_a_literal_false() {
        assert!(walk("{ a { ...F } } fragment F on A { ... @defer { b } }").0);
        assert!(walk("{ a { ...F @defer } } fragment F on A { b }").0);
        assert!(walk("query($v: Boolean) { a { ... @defer(if: $v) { b } } }").0);
        assert!(!walk("{ a { ... @defer(if: false) { b } } }").0);
        assert!(!walk("{ a @skip(if: true) { ... @defer { b } } }").0);
        assert!(!walk("{ a { ...F @include(if: false) } } fragment F on A { ... @defer { b } }").0);
        assert!(walk("query($v: Boolean!) { a @skip(if: $v) { ... @defer { b } } }").0);
        assert!(!walk("{ a { ... { b } } }").0);
    }

    // worked out once without the values, read per request with them
    #[test]
    fn defer_guards_read_the_variables() {
        let on = |text: &str, vars: &str| {
            let doc = crate::query_planner::planner::doc::parse(text).unwrap();
            let op = select_operation(&doc, None).unwrap();
            let variables = CoerceVariablesPayload {
                variables_map: Some(sonic_rs::from_str(vars).unwrap()),
            };
            DeferGuards::of(&doc, op).any_holds(&doc, &variables)
        };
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
    fn tells_local_operations_apart() {
        let (_, root) =
            walk("{ __typename ...F } fragment F on Query { __schema { types { name } } }");
        assert!(!root.subgraph && root.introspection);
        // a literal skip leaves nothing for the subgraphs
        let (_, root) = walk("{ __typename me @skip(if: true) { id } }");
        assert!(!root.subgraph && !root.introspection);
        // a variable may turn it on
        let (_, root) = walk("query($v: Boolean!) { __typename me @include(if: $v) { id } }");
        assert!(root.subgraph);
    }

    // only the operation that runs counts, not another one or a field a literal turns off
    #[test]
    fn introspection_only_in_what_runs() {
        let introspects = |text: &str, name: Option<&str>| {
            let doc = crate::query_planner::planner::doc::parse(text).unwrap();
            let op = select_operation(&doc, name).unwrap();
            SelectionWalker {
                doc: &doc,
                visited_fragments: Vec::new(),
            }
            .introspects(op.set)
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
