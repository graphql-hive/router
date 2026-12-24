//! Plans an operation with the planner (`planner`) and builds the program the executor runs
//! (`program`); an operation it can't plan is a `ProgramError`. Also turns a plan into the
//! query plan shown to clients and plugins (`plan_nodes`).

use crate::executor::execution::operation_name::OperationNameForwardConfig;

use crate::query_planner::ast::defer::{
    DeferDisplay, DeferId, DeferLayout, DeferPart, PartPathSegment,
};
use crate::query_planner::planner::cond::RunWhen;
use crate::query_planner::planner::doc;
use crate::query_planner::planner::lex::{push_min, FxMap};
use crate::query_planner::planner::text::defer_dir;
use crate::query_planner::planner::{cond, display, op, plan, print, schema};

use crate::pipeline::progressive_override::RequestOverrideContext;
use crate::query_planner::{
    ast::{operation::SubgraphFetchOperation, requires::RequiresSelectionSet},
    federation_spec::join_field::JoinFieldDirective,
    federation_spec::join_field::OverrideLabel,
    planner::plan_nodes::{
        any_of, custom_scalar_paths_for_document, BatchFetchNode, ConditionGroup, EntityBatch,
        EntityBatchAlias, EntityReuse, FetchContext, FetchId, FetchIdList, FetchNode,
        FetchNodePathSegment, FetchRewrite, FlattenNode, FlattenNodePath, KeyRenamer, PathSegment,
        PlanNode, Planning, QueryPlan, SubscriptionNode, TypeCondition, ValueSetter,
    },
    state::supergraph_state::{OperationKind, SupergraphState},
};

mod exposed;
use self::exposed::*;

/// The supergraph as the planner reads it. It borrows the SDL it was loaded from.
pub struct PlannerSchemas<'s> {
    /// the schema per set of progressive override labels that are on (bit i: label i of
    /// `schema.override_labels`), loaded the first time a request has that set
    // a Mutex: under threads it beats RwLock (~20x) and moka (~9x) on hits
    variants: std::sync::Mutex<FxMap<u64, std::sync::Arc<schema::Schema<'s>>>>,
    /// `schema.override_labels` as the router reads them
    labels: Vec<OverrideLabel>,
    /// every label off
    schema: schema::Schema<'s>,
    sdl: &'s str,
}

/// label sets kept at once, see `PlannerSchemas::schema_for_mask`
const VARIANTS: usize = 64;

impl<'s> PlannerSchemas<'s> {
    pub fn new(sdl: &'s str) -> Result<Self, String> {
        let schema = schema::load(sdl)?;
        if schema.override_labels.len() > 64 {
            return Err("more than 64 progressive override labels".into());
        }
        let labels = schema
            .override_labels
            .iter()
            .map(|l| JoinFieldDirective::parse_override_label(l))
            .collect();
        Ok(Self {
            variants: Default::default(),
            labels,
            schema,
            sdl,
        })
    }

    /// Subgraph requests ask for matching object type fragments through an interface, see
    /// `query_planner.experimental_abstract_type_folding`
    pub fn with_abstract_type_folding(mut self, on: bool) -> Self {
        self.schema.fold = on;
        self
    }

    /// Does the supergraph have progressive override labels?
    pub fn has_labels(&self) -> bool {
        !self.labels.is_empty()
    }

    /// The labels on for this request, as bits (see `variants`). Same rules as the router's
    /// planner: a flag when it's active, a percentage when the request's value is below it.
    pub fn active_label_mask(&self, overrides: &RequestOverrideContext) -> u64 {
        let mut mask = 0;
        for (i, l) in self.labels.iter().enumerate() {
            let is_active = match l {
                OverrideLabel::Custom(flag) => overrides.active_flags.contains(flag),
                OverrideLabel::Percentage(p) => overrides.percentage_value < *p,
            };
            mask |= (is_active as u64) << i;
        }
        mask
    }

    /// Runs `plan`, a `plan_and_program` of these schemas, and tells which labels the result
    /// depends on: a request with the same ones of these on gets the same, whatever other
    /// labels it has.
    pub fn with_asked_labels<R>(
        &self,
        plan: impl FnOnce() -> R,
    ) -> (R, impl Iterator<Item = &OverrideLabel>) {
        let (planned, asked) = schema::asked_labels(plan);
        let labels = self.labels.iter().enumerate();
        let asked = labels.filter_map(move |(i, l)| (asked & 1 << i != 0).then_some(l));
        (planned, asked)
    }

    /// The schema with labels `on`, None when it can't load (it loaded with all of them off,
    /// so it shouldn't happen).
    fn schema_for_mask(&self, on: u64) -> Option<std::sync::Arc<schema::Schema<'s>>> {
        if let Some(schema) = self.variants.lock().ok()?.get(&on) {
            return Some(std::sync::Arc::clone(schema));
        }
        let labels = (0..self.labels.len())
            .filter(|i| on & (1 << i) != 0)
            .map(|i| self.schema.override_labels[i])
            .collect();
        let mut schema = schema::load_with(self.sdl, labels).ok()?;
        schema.fold = self.schema.fold;
        let mut variants = self.variants.lock().ok()?;
        // Evict all variants together to avoid tracking recency on every lookup.
        if variants.len() >= VARIANTS {
            variants.clear();
        }
        Some(std::sync::Arc::clone(
            variants
                .entry(on)
                .or_insert_with(|| std::sync::Arc::new(schema)),
        ))
    }

    /// The schema with labels `on`: the one with all of them off, or a variant kept in `held`
    fn schema_in<'h>(
        &'h self,
        on: u64,
        held: &'h mut Option<std::sync::Arc<schema::Schema<'s>>>,
    ) -> Option<&'h schema::Schema<'s>> {
        if on == 0 {
            return Some(&self.schema);
        }
        Some(&**held.insert(self.schema_for_mask(on)?))
    }

    pub fn schema(&self) -> &schema::Schema<'s> {
        &self.schema
    }

    /// The plan for `query` as text (see `crate::query_planner::planner::display`), with override labels `on` (see
    /// `active_label_mask`). For people and snapshots: dev-cli and the planner tests.
    pub fn render(&self, query: &str, on: u64) -> Result<String, String> {
        let mut held = None;
        let s = self
            .schema_in(on, &mut held)
            .ok_or("can't load the supergraph for these override labels")?;
        let op = op::parse(query, s)?;
        let p = plan::plan(s, &op);
        Ok(crate::query_planner::planner::display::render(
            &p,
            &print::requests(&p),
        ))
    }

    /// The program for `input`, or the reason there's none. Cached by
    /// the plan cache under `input.cache_key()`, see `plan_operation_with_cache`.
    ///
    /// `forwarded` is the operation's name and which subgraphs get it, the name is part of the
    /// request text, so it's baked in here. It and `max_aliases` (the most `_entities` aliases
    /// one request to the subgraph carries) follow from the text and the router's options.
    /// Planning gives up at `deadline`.
    pub fn program(
        &self,
        input: &PlanningInput<'_>,
        forwarded: Option<(&str, &OperationNameForwardConfig)>,
        max_aliases: impl Fn(&str) -> usize,
        deadline: Option<std::time::Instant>,
    ) -> Result<std::sync::Arc<crate::executor::program::ExecutionProgram>, ProgramError> {
        self.with_requests(
            input,
            &max_aliases,
            deadline,
            ProgramError::at,
            |s, p, requests| {
                let opts = crate::executor::program::CompileOptions {
                    entity_reuse: input.reuse,
                    defer: input.defer,
                    describe_reuse: false,
                };
                let mut program = crate::executor::program::build_for(s, p, requests, opts)
                    .map_err(|too_large| ProgramError::TooLarge(too_large.0))?;
                if let Some((name, config)) = forwarded {
                    name_requests(&mut program, name, config);
                }
                cap_waves(&mut program, &max_aliases);
                Ok(std::sync::Arc::new(program))
            },
        )
    }

    /// The plan for `query`, the client's document, `None` for what isn't covered yet.
    pub fn plan(
        &self,
        query: &str,
        supergraph: &SupergraphState,
        labels: u64,
    ) -> Option<QueryPlan<Planning>> {
        self.plan_with(query, supergraph, labels, false)
    }

    /// Like `plan`, but with `flat_defer` a `@defer`red part is planned as plain fetches,
    /// for one response with everything in it (`@defer` off, or the node addon)
    pub fn plan_with(
        &self,
        query: &str,
        supergraph: &SupergraphState,
        labels: u64,
        flat_defer: bool,
    ) -> Option<QueryPlan<Planning>> {
        let parsed = super::planner::doc::Parsed::new(query.into()).ok()?;
        let input = PlanningInput {
            parsed: &parsed,
            name: None,
            labels,
            rejected: &[],
            reuse: false,
            defer: !flat_defer,
        };
        self.with_plan(supergraph, &input, &|_| usize::MAX, |_, _, _, plan| plan)
            .ok()
    }

    /// The plan `program` runs for `input`, to show the client: what authorization or the
    /// plugins' filters took out left out, `@defer`red parts as `program` makes them.
    /// Planning gives up at `deadline`.
    pub fn exposed_plan(
        &self,
        input: &PlanningInput<'_>,
        max_aliases: &dyn Fn(&str) -> usize,
        deadline: Option<std::time::Instant>,
    ) -> Result<display::FetchPlan, String> {
        self.with_requests(input, max_aliases, deadline, unfetchable, |_, p, reqs| {
            if !input.defer {
                return Ok(display::fetch_plan(p, reqs, None));
            }
            let selections = defer_layout(p).display.parts;
            let defers: Vec<display::DeferInfo> = p
                .defers
                .iter()
                .zip(selections)
                .map(|(d, selection)| {
                    let (label, if_variable) =
                        defer_dir(p.op.text(frag_dirs(p.op, d.inline))).unwrap_or_default();
                    display::DeferInfo {
                        label: label.map(String::from),
                        if_variable: if_variable.map(|v| v.trim_start_matches('$').to_string()),
                        selection,
                    }
                })
                .collect();
            Ok(display::fetch_plan(p, reqs, Some(&defers)))
        })
    }

    /// The node addon's plan for the operation called `name`: the plan nodes, and the program
    /// built from the same plan, which says how the response is written. `@defer` is planned
    /// as plain fetches, like `@defer` turned off. `max_aliases` is like `program`'s.
    /// Fails with what it doesn't cover yet, or why the operation can't be planned.
    pub fn plan_and_program(
        &self,
        parsed: &super::planner::doc::Parsed,
        name: Option<&str>,
        supergraph: &SupergraphState,
        labels: u64,
        max_aliases: &dyn Fn(&str) -> usize,
        entity_reuse: bool,
    ) -> Result<
        (
            QueryPlan<Planning>,
            crate::executor::program::ExecutionProgram,
        ),
        String,
    > {
        let input = PlanningInput {
            parsed,
            name,
            labels,
            rejected: &[],
            reuse: entity_reuse,
            defer: false,
        };
        self.with_plan(supergraph, &input, max_aliases, |s, p, requests, plan| {
            s.ask_reader_labels(p.op);
            if !entity_reuse {
                let mut program =
                    crate::executor::program::build_for(s, p, requests, Default::default())
                        .map_err(|too_large| format!("Operation too large: {}", too_large.0))?;
                cap_waves(&mut program, max_aliases);
                return Ok((plan, program));
            }
            let (mut program, described) =
                crate::executor::program::build_described(s, p, requests)
                    .map_err(|too_large| format!("Operation too large: {}", too_large.0))?;
            cap_waves(&mut program, max_aliases);
            let mut node = plan.into_node();
            if let Some(node) = node.as_mut() {
                show_reuse(node, &program, &described)?;
            }
            let plan = QueryPlan::new(node).map_err(|e| e.to_string())?;
            Ok((plan, program))
        })?
    }
    /// The plan nodes for `input`, handed to `then` with the planner's plan and requests they
    /// came from
    fn with_plan<R>(
        &self,
        supergraph: &SupergraphState,
        input: &PlanningInput<'_>,
        max_aliases: &dyn Fn(&str) -> usize,
        then: impl FnOnce(&schema::Schema, &plan::Plan, &[print::Request], QueryPlan<Planning>) -> R,
    ) -> Result<R, String> {
        let flat_defer = !input.defer;
        self.with_requests(input, max_aliases, None, unfetchable, |s, p, requests| {
            let plan = plan_nodes(s, p, requests, flat_defer, supergraph)?;
            Ok(then(s, p, requests, plan))
        })
    }

    /// The planner's plan and requests for `input`, handed to `then`. Planning gives up at
    /// `deadline`; `unplannable` says why for a plan with something nothing can fetch.
    fn with_requests<R, E: From<op::OpError> + From<&'static str>>(
        &self,
        input: &PlanningInput<'_>,
        max_aliases: &dyn Fn(&str) -> usize,
        deadline: Option<std::time::Instant>,
        unplannable: impl FnOnce(&schema::Schema, &plan::PlanningIssue) -> E,
        then: impl FnOnce(&schema::Schema, &plan::Plan, &[print::Request]) -> Result<R, E>,
    ) -> Result<R, E> {
        let mut held = None;
        let s = self
            .schema_in(input.labels, &mut held)
            .ok_or("the supergraph can't load with these override labels")?;
        let doc = input.parsed.doc();
        let mut op = op::from_doc(doc, s, input.name)?;
        if !input.rejected.is_empty() {
            op::mask_written(&mut op, doc, input.rejected);
        }
        let p = plan::plan_by(s, &op, input.reuse, input.defer, deadline);
        // nothing can fetch what the operation asks for there
        if let Some(spot) = p.spots.first() {
            return Err(unplannable(s, spot));
        }
        // the planner reads context values only in entity fetches
        debug_assert!(p.fetches.iter().all(|x| x.ctx.is_empty() || x.is_entity()));
        let requests = print::requests_capped(&p, |sg| max_aliases(s.sg_names[sg as usize]));
        // the subgraph would get a variable nobody declared or sent
        if requests.iter().any(|r| r.unlinked_ctx) {
            return Err("a @fromContext argument with no context value".into());
        }
        then(s, &p, &requests)
    }
}

/// Why the plan shown to clients and the node addon has no plan for an operation the
/// planner can't fully fetch
fn unfetchable(_: &schema::Schema, _: &plan::PlanningIssue) -> String {
    "nothing can fetch some of the fields".into()
}

const UNREADABLE: &str = "the router can't read its own subgraph operation back";
const REQUIRES: &str = "a fetch's requires can't be written as a selection";

/// How many @fromContext waves one request of each entity call carries: every wave repeats
/// all of the request's aliases, so the subgraph's alias limit divided by them
fn cap_waves(
    program: &mut crate::executor::program::ExecutionProgram,
    max_aliases: &dyn Fn(&str) -> usize,
) {
    for r in program.requests.iter_mut() {
        let n = match &r.kind {
            crate::executor::program::RequestKind::Entities(aliases) => aliases.len().max(1),
            _ => continue,
        };
        let max = max_aliases(&r.sg_name);
        if let Some(ctx) = r.ctx.as_mut() {
            ctx.waves_per_request = (max / n).clamp(1, crate::executor::program::GROUP_WAVES);
        }
    }
}

/// What a plan is made from, gathered once per request: the plan cache key, the program and
/// the plan shown to the client all read it, so they can't disagree on what changes a plan.
pub struct PlanningInput<'a> {
    /// The text the planner reads, parsed
    pub parsed: &'a super::planner::doc::Parsed,
    /// Which operation of the document, when it has several
    pub name: Option<&'a str>,
    /// The override labels on (`PlannerSchemas::active_label_mask`), 0 for none
    pub labels: u64,
    /// Written fields authorization or the plugins' filters took out, as indexes into the
    /// parse's field table (`OperationFilterOutput::rejected_fields`): left out of the plan
    pub rejected: &'a [u32],
    /// Planned for entity reuse (`traffic_shaping.entity_reuse`)
    pub reuse: bool,
    /// `@defer` makes parts: it's on and the operation has one the variables can turn on.
    /// Otherwise a deferred part is planned with the rest.
    pub defer: bool,
}

impl PlanningInput<'_> {
    /// The plan cache key: everything that changes the plan for one supergraph. `defer` isn't
    /// in: it follows from the text and the supergraph's options, like the forwarded name and
    /// the alias limits.
    pub fn cache_key(&self) -> u128 {
        use std::hash::Hash;
        let mut hasher = crate::utils::Blake3Hasher::default();
        self.parsed.text().hash(&mut hasher);
        self.name.hash(&mut hasher);
        self.reuse.hash(&mut hasher);
        self.labels.hash(&mut hasher);
        // an empty list hashes to nothing: the key stays what it was without plugins
        if !self.rejected.is_empty() {
            self.rejected.hash(&mut hasher);
        }
        hasher.finish_u128()
    }
}

#[cfg(test)]
mod tests {

    use super::{OverrideLabel, PlannerSchemas, PlanningInput, SupergraphState};
    use crate::query_planner::planner::doc::Parsed;

    fn parse(query: &str) -> Parsed {
        Parsed::new(query.into()).unwrap()
    }

    /// `query` planned with no name, override labels or entity reuse
    fn input<'a>(parsed: &'a Parsed, rejected: &'a [u32], defer: bool) -> PlanningInput<'a> {
        PlanningInput {
            parsed,
            name: None,
            labels: 0,
            rejected,
            reuse: false,
            defer,
        }
    }
    use crate::query_planner::tests::testkit::read_supergraph_state;

    /// The operations plan fully against `supergraph`, and the plans are ones the executor takes.
    /// One test per supergraph, so each loads once and they run side by side.
    fn plans_operations(supergraph: &str, operations: &[&str]) {
        let sdl = std::fs::read_to_string(supergraph).unwrap();
        let state = read_supergraph_state(supergraph);
        let planner = PlannerSchemas::new(&sdl).unwrap();
        for operation in operations {
            let query = std::fs::read_to_string(operation).unwrap();
            let plan = planner
                .plan(&query, &state, 0)
                .unwrap_or_else(|| panic!("{operation} isn't planned"));
            let plan = plan.into_executable();
            assert!(plan.schedule().fetch_count() > 0, "{operation}");
        }
    }

    // a variable's default can hold the same text as the `_entities` call: only the call is renamed
    #[test]
    fn batch_rename_leaves_strings_alone() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) @join__type(graph: B) {
  first: Item @join__field(graph: A)
  second: Item @join__field(graph: A)
}
type Item @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  label(text: String): String @join__field(graph: B)
}
"#;
        // the same selection at two paths: one alias, which the plan nodes show as a batch
        let query = r#"query($s: String = "_entities(representations:$representations)") {
            first { label(text: $s) }
            second { label(text: $s) }
        }"#;
        let planner = PlannerSchemas::new(SDL).unwrap();
        let state = crate::query_planner::state::supergraph_state::SupergraphState::new(
            &crate::sdl::parse(SDL).unwrap(),
        );
        let (plan, _) = planner
            .plan_and_program(&parse(query), None, &state, 0, &|_| usize::MAX, false)
            .unwrap();
        let plan = serde_json::to_value(&plan).unwrap();
        let batch = &plan["node"]["nodes"][1];
        assert_eq!(batch["kind"], "BatchFetch", "{plan:#}");
        assert_eq!(
            batch["operation"],
            r#"query($__batch_reps_0:[_Any!]!,$s:String = "_entities(representations:$representations)"){_e0:_entities(representations:$__batch_reps_0){...on Item{label(text:$s)}}}"#
        );
    }

    /// The labels `query`'s plan depends on, for every set of labels on. Checks they're enough,
    /// with and without entity reuse: two sets with the same ones of them have to get the same
    /// plan.
    fn asked_labels(sdl: &str, query: &str) -> Vec<Vec<String>> {
        let state = SupergraphState::new(&crate::sdl::parse(sdl).unwrap());
        let planner = PlannerSchemas::new(sdl).unwrap();
        let bit = |l: &OverrideLabel| 1u64 << planner.labels.iter().position(|x| x == l).unwrap();
        let plan = |on: u64, reuse: bool| {
            let (planned, asked) = planner.with_asked_labels(|| {
                planner.plan_and_program(&parse(query), None, &state, on, &|_| usize::MAX, reuse)
            });
            let (plan, _) = planned.unwrap_or_else(|e| panic!("{query}: {e}"));
            let asked: Vec<_> = asked.collect();
            let mask = asked.iter().fold(0, |mask, l| mask | bit(l));
            let names: Vec<String> = asked.iter().map(|l| l.to_string()).collect();
            (serde_json::to_string(&plan).unwrap(), mask, names)
        };
        let sets = 0..1u64 << planner.labels.len();
        for reuse in [true, false] {
            let plans: Vec<_> = sets.clone().map(|on| plan(on, reuse)).collect();
            for (a, (plan, mask, _)) in plans.iter().enumerate() {
                for (b, (other, other_mask, _)) in plans.iter().enumerate() {
                    if (a ^ b) as u64 & mask == 0 {
                        assert_eq!((plan, mask), (other, other_mask), "{query}: {a:b} {b:b}");
                    }
                }
            }
        }
        sets.map(|on| plan(on, false).2).collect()
    }

    #[test]
    fn plans_tell_which_labels_they_depend_on() {
        let sdl = |name: &str| {
            std::fs::read_to_string(format!("fixture/tests/{name}.supergraph.graphql")).unwrap()
        };
        let simple = sdl("simple-progressive-overrides");
        let none: [&str; 0] = [];
        for labels in asked_labels(&simple, "{ aFeed { id } }") {
            assert_eq!(labels, none);
        }
        // a deferred part is planned with the rest
        for query in [
            "{ aFeed { createdAt } }",
            "{ aFeed { id ... @defer { createdAt } } }",
        ] {
            for labels in asked_labels(&simple, query) {
                assert_eq!(labels, ["75%"], "{query}");
            }
        }
        // what a label turns on can depend on another one: only asked about when it's on
        let nested = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") B @join__graph(name: "b", url: "") C @join__graph(name: "c", url: "") }
type Query @join__type(graph: A) @join__type(graph: B) @join__type(graph: C) { item: Item @join__field(graph: A) }
type Item @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  price: Int @join__field(graph: A, overrideLabel: "x") @join__field(graph: B, override: "a", requires: "weight", overrideLabel: "x")
  weight: Int @join__field(graph: B, external: true) @join__field(graph: A, overrideLabel: "percent(5)") @join__field(graph: C, override: "a", overrideLabel: "percent(5)")
}"#;
        let asked = asked_labels(nested, "{ item { price } }");
        let on = |labels: &[&str]| asked.iter().filter(|a| *a == labels).count();
        assert_eq!((on(&["x"]), on(&["5%", "x"])), (2, 2), "{asked:?}");
    }

    // fields with `@fromContext` arguments are looked up by name: `field` changes how `k` is
    // written, though `b` has no `B` to ask it on
    #[test]
    fn plans_tell_the_labels_of_context_readers() {
        let sdl = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") B @join__graph(name: "b", url: "") }
type Query @join__type(graph: A) @join__type(graph: B) { k: K @join__field(graph: B) }
union K @join__type(graph: A) @join__type(graph: B) @join__unionMember(graph: A, member: "A") @join__unionMember(graph: A, member: "B") @join__unionMember(graph: B, member: "A") @context(name: "a__k") = A | B
type A @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") { id: ID! prop: String }
type B @join__type(graph: A, key: "id") { id: ID! prop: String v: V }
type V @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  field: Int @join__field(graph: A, contextArguments: [{context: "a__k", name: "a", type: "String", selection: "... on A { prop } ... on B { prop }"}], overrideLabel: "field") @join__field(graph: B, override: "a", overrideLabel: "field")
}"#;
        let query = "query($c: Boolean!) { k { ... on A { id } } k @include(if: $c) { ... on B { v { field } } } }";
        for labels in asked_labels(sdl, query) {
            assert_eq!(labels, ["field"]);
        }
    }

    // what authorization took out is where its name starts in the text, for the actual cost
    #[test]
    fn program_lists_the_masked_fields() {
        let path = "fixture/tests/abstract-types.supergraph.graphql";
        let sdl = std::fs::read_to_string(path).unwrap();
        let planner = PlannerSchemas::new(&sdl).unwrap();
        let query = "{ products { id dimensions { size } } }";
        let doc = super::super::planner::doc::parse(query).unwrap();
        let rejected: Vec<u32> = (0..doc.fields.len() as u32)
            .filter(|&i| doc.fields[i as usize].name == "dimensions")
            .collect();
        let program = planner
            .program(
                &input(&parse(query), &rejected, false),
                None,
                |_| usize::MAX,
                None,
            )
            .unwrap();
        assert_eq!(
            &*program.masked,
            &[query.find("dimensions").unwrap() as u32]
        );
    }

    // a contextual field authorization took out reads nothing: its context's field isn't
    // fetched for it
    #[test]
    fn masked_contextual_field_skips_its_context_input() {
        let path = "fixture/tests/context-with-directives.supergraph.graphql";
        let sdl = std::fs::read_to_string(path).unwrap();
        let planner = PlannerSchemas::new(&sdl).unwrap();
        let query = "{ user { id vault { id balance } } }";
        let doc = super::super::planner::doc::parse(query).unwrap();
        let rejected: Vec<u32> = (0..doc.fields.len() as u32)
            .filter(|&i| doc.fields[i as usize].name == "balance")
            .collect();
        let program = planner
            .program(
                &input(&parse(query), &rejected, false),
                None,
                |_| usize::MAX,
                None,
            )
            .unwrap();
        for r in &program.requests {
            let body = String::from_utf8_lossy(&r.body_prefix);
            assert!(!body.contains("secret"), "{body}");
        }
    }

    // what the program keeps in u16 can't hold the operation: a client error, not a program
    // that wraps around
    #[test]
    fn operations_past_the_u16_limits_are_rejected() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { me: User @join__field(graph: A) }
type User @join__type(graph: A) { id: ID! }
"#;
        let planner = PlannerSchemas::new(SDL).unwrap();
        let build = |query: &str| {
            planner.program(
                &input(&parse(query), &[], false),
                None,
                |_| usize::MAX,
                None,
            )
        };
        let aliases = |n: usize| {
            let mut q = String::from("{ me {");
            for i in 0..n {
                q.push_str(&format!(" a{i}: id"));
            }
            q.push_str(" } }");
            q
        };
        assert!(build(&aliases(1000)).is_ok());
        let too_many = build(&aliases(70_000)).err().expect("too many keys");
        assert!(
            matches!(too_many, super::ProgramError::TooLarge(_)),
            "{too_many:?}"
        );
        let long = format!("{{ me {{ {}: id }} }}", "a".repeat(70_000));
        let too_long = build(&long).err().expect("a key too long");
        assert!(
            matches!(too_long, super::ProgramError::TooLarge(_)),
            "{too_long:?}"
        );
    }

    // a program whose requests wait on each other: nothing ever goes, and the run says so
    #[test]
    fn stuck_requests_are_an_error() {
        use crate::executor::execution::plan::driver::stuck;
        use crate::executor::execution::plan::OperationRun;
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { me: User @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  name: String @join__field(graph: B)
}
"#;
        let planner = PlannerSchemas::new(SDL).unwrap();
        let mut program = planner
            .program(
                &input(&parse("{ me { name } }"), &[], false),
                None,
                |_| usize::MAX,
                None,
            )
            .unwrap();
        assert_eq!(program.requests.len(), 2);
        // the root request now waits for the entity one, which waits for it
        let program = std::sync::Arc::get_mut(&mut program).unwrap();
        program.requests[0].deps = Box::new([1]);
        let program = &*program;
        let mut run = OperationRun::new(program, planner.schema(), b"{}");
        let mut out = Vec::new();
        run.prepare_ready_requests(&mut out);
        assert!(out.is_empty());
        assert!(!run.is_done());
        assert_eq!(run.unfinished_requests(), [0, 1]);
        stuck(&mut run);
        let (body, errors) = run.finish();
        assert_eq!(errors, 1);
        let body = String::from_utf8(body).unwrap();
        assert!(body.contains("some subgraph requests never ran"), "{body}");
        assert!(body.contains("INTERNAL_SERVER_ERROR"), "{body}");
    }

    // finding where @fromContext values come from walks each repeated fragment spread once:
    // fragments that spread the next one twice made it 2^depth
    #[test]
    fn context_walk_with_fragments_spread_twice_is_linear() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { ps: [P] @join__field(graph: A) }
type P @join__type(graph: A, key: "id") @context(name: "c") {
  id: ID!
  currency: String @join__field(graph: A)
  items: [I] @join__field(graph: A)
}
type I @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  price: String @join__field(graph: B, contextArguments: [{context: "c", name: "cur", type: "String", selection: "{ currency }"}])
}
"#;
        let planner = PlannerSchemas::new(SDL).unwrap();
        let mut q = String::from("{ ps { ...F0 } }");
        for i in 0..24 {
            q.push_str(&format!(
                " fragment F{i} on P {{ ...F{n} ...F{n} }}",
                n = i + 1
            ));
        }
        q.push_str(" fragment F24 on P { items { price } }");
        let start = std::time::Instant::now();
        let program = planner
            .program(&input(&parse(&q), &[], false), None, |_| usize::MAX, None)
            .unwrap();
        let took = start.elapsed();
        assert!(took < std::time::Duration::from_secs(2), "{took:?}");
        assert_eq!(program.requests.len(), 2);
    }

    // a plugin's end hook that changes an answer gets its custom scalars written back as sent:
    // the request's answer is read with their paths
    #[test]
    fn requests_know_their_custom_scalar_paths() {
        const SDL: &str = r#"
schema @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION) { query: Query }
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
scalar join__FieldSet
scalar link__Import
enum link__Purpose { SECURITY EXECUTION }
enum join__Graph { A @join__graph(name: "a", url: "") }
scalar Decimal @join__type(graph: A)
type Query @join__type(graph: A) { amount: Decimal label: String }
"#;
        let planner = PlannerSchemas::new(SDL).unwrap();
        let state = crate::query_planner::state::supergraph_state::SupergraphState::new(
            &crate::sdl::parse(SDL).unwrap(),
        );
        let program = planner
            .program(
                &input(&parse("{ amount label }"), &[], false),
                None,
                |_| usize::MAX,
                None,
            )
            .unwrap();
        let paths = program.scalar_paths(0, &state).expect("paths");
        assert!(paths.child("amount").is_some_and(|p| p.terminal));
        assert!(paths.child("label").is_none());
        let body = br#"{"data":{"amount":1.123456789012345678901,"label":"A"}}"#;
        let read =
            crate::executor::response::subgraph_response::SubgraphResponse::deserialize_from_bytes(
                bytes::Bytes::from_static(body),
                Some(paths),
            )
            .unwrap();
        assert!(read
            .body()
            .windows(23)
            .any(|w| w == b"1.123456789012345678901"));
    }

    const DEEP_SDL: &str = r#"
schema @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION) { query: Query }
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
scalar join__FieldSet
scalar link__Import
enum link__Purpose { SECURITY EXECUTION }
enum join__Graph { A @join__graph(name: "a", url: "") }
scalar Decimal @join__type(graph: A)
type Query @join__type(graph: A) { amount: Decimal label: String node: Node }
type Node @join__type(graph: A) { id: ID next: Node }
"#;

    /// 28 levels in the operation and 28 in a fragment: fine for a client, but the printed
    /// request inlines the fragment and nests deeper than a client's text may
    fn deep_query() -> String {
        let (nexts, closes) = ("next { ".repeat(28), "} ".repeat(28));
        format!(
            "{{ amount label node {{ {nexts}...Tail {closes}}} }} fragment Tail on Node {{ {nexts}id {closes}}}"
        )
    }

    // the deep printed request still reads back, so a hook gets the raw custom scalars
    #[test]
    fn deep_request_knows_its_custom_scalar_paths() {
        let planner = PlannerSchemas::new(DEEP_SDL).unwrap();
        let state = crate::query_planner::state::supergraph_state::SupergraphState::new(
            &crate::sdl::parse(DEEP_SDL).unwrap(),
        );
        let query = deep_query();
        let program = planner
            .program(
                &input(&parse(&query), &[], false),
                None,
                |_| usize::MAX,
                None,
            )
            .unwrap();
        let paths = program.scalar_paths(0, &state).expect("paths");
        assert!(paths.child("amount").is_some_and(|p| p.terminal));
    }

    // the deep printed request still reads back into a plan (node addon, dev-cli)
    #[test]
    fn deep_request_plans() {
        let planner = PlannerSchemas::new(DEEP_SDL).unwrap();
        let state = crate::query_planner::state::supergraph_state::SupergraphState::new(
            &crate::sdl::parse(DEEP_SDL).unwrap(),
        );
        assert!(planner.plan(&deep_query(), &state, 0).is_some());
    }

    // the printed entity requires of a deep key still read back: it's our own text, not a
    // client's, so the client depth limit doesn't apply
    #[test]
    fn deep_key_plans() {
        let key = format!("{}id{}", "n{".repeat(49), "}".repeat(49));
        let sdl = format!(
            r#"
schema {{ query: Query }}
enum join__Graph {{
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}}
type Query @join__type(graph: A) {{ t: T @join__field(graph: A) }}
type T @join__type(graph: A, key: "{key}") @join__type(graph: B, key: "{key}") {{
  n: N
  x: String @join__field(graph: B)
}}
type N @join__type(graph: A) @join__type(graph: B) {{ id: ID n: N }}
"#
        );
        let planner = PlannerSchemas::new(&sdl).unwrap();
        let state = crate::query_planner::state::supergraph_state::SupergraphState::new(
            &crate::sdl::parse(&sdl).unwrap(),
        );
        assert!(planner.plan("{ t { x } }", &state, 0).is_some());
    }

    /// The response for `query` when every subgraph answers `answer`
    fn respond(sdl: &str, query: &str, answer: &'static str) -> String {
        let planner = PlannerSchemas::new(sdl).unwrap();
        let program = planner
            .program(
                &input(&parse(query), &[], false),
                None,
                |_| usize::MAX,
                None,
            )
            .unwrap();
        let mut run =
            crate::executor::execution::plan::OperationRun::new(&program, planner.schema(), b"{}");
        let mut out = Vec::new();
        while !run.is_done() {
            out.clear();
            run.prepare_ready_requests(&mut out);
            for prepared in out.drain(..) {
                run.complete(
                    prepared.ticket,
                    bytes::Bytes::from_static(answer.as_bytes()),
                );
            }
        }
        String::from_utf8(run.finish().0).unwrap()
    }

    // a grouped `@fromContext` call names its fields `_entities_0`, `_entities_1`…: they read
    // the paths of `_entities`
    #[test]
    fn grouped_entity_calls_find_their_custom_scalar_paths() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
scalar Decimal @join__type(graph: B)
type Query @join__type(graph: A) { ps: [P] @join__field(graph: A) }
type P @join__type(graph: A, key: "id") @context(name: "c") {
  id: ID!
  currency: String @join__field(graph: A)
  items: [I] @join__field(graph: A)
}
type I @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  price: Decimal @join__field(graph: B, contextArguments: [{context: "c", name: "cur", type: "String", selection: "{ currency }"}])
}
"#;
        let planner = PlannerSchemas::new(SDL).unwrap();
        let state = crate::query_planner::state::supergraph_state::SupergraphState::new(
            &crate::sdl::parse(SDL).unwrap(),
        );
        let program = planner
            .program(
                &input(&parse("{ ps { items { price } } }"), &[], false),
                None,
                |_| usize::MAX,
                None,
            )
            .unwrap();
        let index = program
            .requests
            .iter()
            .position(|r| matches!(r.kind, crate::executor::program::RequestKind::Entities(_)))
            .unwrap();
        let paths = program.scalar_paths(index as u32, &state).expect("paths");
        let key = paths.children.keys().next().unwrap().clone();
        assert!(paths.child(&format!("{key}_1")).is_some(), "{paths:?}");
        assert!(paths.child(&format!("{key}_x")).is_none());
    }

    // variable ids stop below the `@defer` block atoms: one past them is refused, not read as
    // a block
    #[test]
    fn too_many_variables_are_refused() {
        let sdl = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { a(n: [Int]): Int b: Int }
"#;
        let planner = PlannerSchemas::new(sdl).unwrap();
        let query = |n: usize| {
            let defs: Vec<String> = (0..n).map(|i| format!("$v{i}:Int")).collect();
            let uses: Vec<String> = (0..n).map(|i| format!("$v{i}")).collect();
            format!(
                "query({},$show:Boolean!) {{ a(n:[{}]) @include(if:$show) ... @defer {{ b }} }}",
                defs.join(","),
                uses.join(",")
            )
        };
        let plan = |n: usize| {
            planner
                .program(
                    &input(&parse(&query(n)), &[], true),
                    None,
                    |_| usize::MAX,
                    None,
                )
                .map(|_| ())
                .map_err(|e| format!("{e:?}"))
        };
        assert!(plan(100).is_ok());
        let err = plan(32_767).expect_err("refused");
        assert!(err.contains("more than 32767 variables"), "{err}");
    }

    // with `@defer` off a deferred fragment is planned with the rest: one request, also in
    // the plan shown to the client
    #[test]
    fn defer_off_plans_one_request() {
        let sdl = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { a: Int b: Int c: C }
type C @join__type(graph: A, key: "id") { id: ID! d: Int }
"#;
        let planner = PlannerSchemas::new(sdl).unwrap();
        for q in ["{ a ... @defer { b } }", "{ c { id ... @defer { d } } }"] {
            let parsed = parse(q);
            let program = planner
                .program(&input(&parsed, &[], false), None, |_| usize::MAX, None)
                .unwrap();
            assert_eq!(program.requests.len(), 1, "{q}");
            let plan = planner
                .exposed_plan(&input(&parsed, &[], false), &|_| usize::MAX, None)
                .unwrap();
            let plan = serde_json::to_string(&plan).unwrap();
            assert_eq!(plan.matches("Fetch").count(), 1, "{q}: {plan}");
        }
    }

    // the response-shape cost reads what was fetched: a null in a non-null place doesn't take
    // its object with it there, as it does in the response
    #[test]
    fn cost_shape_keeps_objects_a_null_bubbles_out_of() {
        let sdl = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { product: Product }
type Product @join__type(graph: A) { sku: String! label: String }
"#;
        let planner = PlannerSchemas::new(sdl).unwrap();
        let program = planner
            .program(
                &input(&parse("{ product { sku label } }"), &[], false),
                None,
                |_| usize::MAX,
                None,
            )
            .unwrap();
        let mut run =
            crate::executor::execution::plan::OperationRun::new(&program, planner.schema(), b"{}");
        let mut out = Vec::new();
        run.prepare_ready_requests(&mut out);
        let body = r#"{"data":{"product":{"label":"A","sku":null}}}"#;
        run.complete(out[0].ticket, bytes::Bytes::from_static(body.as_bytes()));
        let mut shape = Vec::new();
        crate::executor::projection::response::typed_data(&run, None, &mut shape);
        let shape = String::from_utf8(shape).unwrap();
        assert!(shape.contains(r#""label":"A""#), "{shape}");
        let response = String::from_utf8(run.finish().0).unwrap();
        assert!(response.contains(r#""product":null"#), "{response}");
    }

    // same when authorization took the non-null field out: the object around it still costs
    #[test]
    fn cost_shape_keeps_objects_around_a_rejected_field() {
        use crate::executor::operation_filter::PathSegment::Field;
        let sdl = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { user: User! }
type User @join__type(graph: A) { id: ID list: [Int] secret: String! }
"#;
        let planner = PlannerSchemas::new(sdl).unwrap();
        let program = planner
            .program(
                &input(&parse("{ user { id list secret } }"), &[], false),
                None,
                |_| usize::MAX,
                None,
            )
            .unwrap();
        let mut run =
            crate::executor::execution::plan::OperationRun::new(&program, planner.schema(), b"{}");
        let mut out = Vec::new();
        run.prepare_ready_requests(&mut out);
        let body = r#"{"data":{"user":{"id":"1","list":[1,2],"secret":"s"}}}"#;
        run.complete(out[0].ticket, bytes::Bytes::from_static(body.as_bytes()));
        let rejected =
            crate::pipeline::trie::Trie::from_paths(&[vec![Field("user"), Field("secret")]]);
        let mut shape = Vec::new();
        crate::executor::projection::response::typed_data(&run, Some(&rejected), &mut shape);
        let shape = String::from_utf8(shape).unwrap();
        assert!(shape.contains(r#""user":{"#), "{shape}");
        assert!(shape.contains(r#""list":[1,2]"#), "{shape}");
    }

    // the same key under two type conditions: an error path can go through either one
    #[test]
    fn error_path_cut_tries_each_typed_copy_of_a_key() {
        use crate::executor::response::graphql_error::{
            GraphQLError, GraphQLErrorPath, GraphQLErrorPathSegment as Seg,
        };
        let sdl = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { items: [Item] }
union Item @join__type(graph: A) @join__unionMember(graph: A, member: "RawItem") @join__unionMember(graph: A, member: "StructuredItem") = RawItem | StructuredItem
type RawItem @join__type(graph: A) { data: Raw }
type StructuredItem @join__type(graph: A) { data: Details }
type Raw @join__type(graph: A) { other: String }
type Details @join__type(graph: A) { name: String }
"#;
        let planner = PlannerSchemas::new(sdl).unwrap();
        let query = "{ items { ... on RawItem { data { other } } ... on StructuredItem { data { name } } } }";
        let program = planner
            .program(
                &input(&parse(query), &[], false),
                None,
                |_| usize::MAX,
                None,
            )
            .unwrap();
        let run =
            crate::executor::execution::plan::OperationRun::new(&program, planner.schema(), b"{}");
        let key = |k: &str| Seg::String(k.into());
        let path = vec![key("items"), Seg::Index(0), key("data"), key("name")];
        let mut error = GraphQLError::from("boom");
        error.path = Some(GraphQLErrorPath {
            segments: path.clone(),
        });
        crate::executor::projection::defer::cut_to_selection(&run, &mut error);
        let got = error.path.map(|p| p.segments.len());
        assert_eq!(got, Some(path.len()));
    }

    /// The response for `query` and the bodies sent, every request answered by `answer(body)`
    fn run_with(
        sdl: &str,
        query: &str,
        answer: impl Fn(&str) -> &'static str,
    ) -> (String, Vec<String>) {
        run_with_vars(sdl, query, b"{}", answer)
    }

    /// `run_with`, with `variables`
    fn run_with_vars(
        sdl: &str,
        query: &str,
        variables: &[u8],
        answer: impl Fn(&str) -> &'static str,
    ) -> (String, Vec<String>) {
        let planner = PlannerSchemas::new(sdl).unwrap();
        let program = planner
            .program(
                &input(&parse(query), &[], false),
                None,
                |_| usize::MAX,
                None,
            )
            .unwrap();
        let mut run = crate::executor::execution::plan::OperationRun::new(
            &program,
            planner.schema(),
            variables,
        );
        let (mut out, mut sent) = (Vec::new(), Vec::new());
        while !run.is_done() {
            out.clear();
            run.prepare_ready_requests(&mut out);
            if out.is_empty() {
                break;
            }
            for prepared in out.drain(..) {
                let body = String::from_utf8(prepared.body).unwrap();
                let reply = answer(&body);
                sent.push(body);
                let done =
                    run.complete(prepared.ticket, bytes::Bytes::from_static(reply.as_bytes()));
                // the caller adds a subgraph's errors, as the pipeline does
                if let crate::executor::execution::plan::Completion::Done {
                    errors: Some(_), ..
                } = done
                {
                    run.error(br#"{"message":"subgraph error"}"#);
                }
            }
        }
        (String::from_utf8(run.finish().0).unwrap(), sent)
    }

    // a fragment spread under @include whose fields come from another subgraph (back at the
    // root, or a shared object split across two): with the condition false they're not
    // asked for (the root ones not even sent), with it true they come
    #[test]
    fn a_skipped_spread_sends_nothing_for_its_lifted_fields() {
        let shapes = include_str!("../../../fixture/tests/diff-shapes.supergraph.graphql");
        const WRAP: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) @join__type(graph: B) {
  wrap: Wrap @join__field(graph: A) @join__field(graph: B)
  user: User @join__field(graph: A)
}
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  wrap: Wrap @join__field(graph: A) @join__field(graph: B)
}
type Wrap @join__type(graph: A) @join__type(graph: B) {
  aField: String @join__field(graph: A)
  bField: String @join__field(graph: B)
}
"#;
        let cases = [
            (shapes, "query($c: Boolean!) { node { ...X @include(if: $c) } } fragment X on Query { bField }"),
            (shapes, "query($c: Boolean!) { node { ... on Query @include(if: $c) { ...X } } } fragment X on Query { bField }"),
            (WRAP, "query($c: Boolean!) { wrap { aField ...X @include(if: $c) } user { wrap { aField ...X @include(if: $c) } } } fragment X on Wrap { bField }"),
        ];
        let answer = |body: &str| -> &'static str {
            if body.contains("_entities") {
                r#"{"data":{"_entities":[{"wrap":{"bField":"b"}}]}}"#
            } else if body.contains("node") {
                r#"{"data":{"node":{"__typename":"Query"}}}"#
            } else if body.contains("user") {
                r#"{"data":{"wrap":{"aField":"a"},"user":{"__typename":"User","id":"1","wrap":{"aField":"a"}}}}"#
            } else if body.contains("wrap") {
                r#"{"data":{"wrap":{"bField":"b"}}}"#
            } else {
                r#"{"data":{"bField":"b"}}"#
            }
        };
        for (sdl, query) in cases {
            let (response, sent) = run_with_vars(sdl, query, br#"{"c":false}"#, answer);
            // the shared object's field is sent under the condition, like an inline fragment's
            let asked = |b: &&String| {
                b.contains("bField") && (sdl == shapes || !b.contains("@include(if:$c)"))
            };
            assert!(
                !sent.iter().any(|b| asked(&b)) && !response.contains("bField"),
                "{query}\n{response}\n{sent:#?}"
            );
            let (response, sent) = run_with_vars(sdl, query, br#"{"c":true}"#, answer);
            assert!(
                response.contains(r#""bField":"b""#),
                "{query}\n{response}\n{sent:#?}"
            );
        }
    }

    // one entity under two `@context` ancestors: its nested object gets each one's
    // `@fromContext` value, not the last one twice
    #[test]
    fn a_shared_child_gets_each_contexts_value() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
}
type Query @join__type(graph: A) { stores: [Store] @join__field(graph: A) }
type Store @join__type(graph: A, key: "id") @context(name: "s") {
  id: ID!
  currency: String @join__field(graph: A)
  product: Product @join__field(graph: A)
}
type Product @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  offer: Offer @join__field(graph: B)
}
type Offer @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  price: Int @join__field(graph: C, contextArguments: [{context: "s", name: "cur", type: "String", selection: "{ currency }"}])
}
"#;
        let (response, sent) = run_with(
            SDL,
            "{ stores { currency product { offer { price } } } }",
            |body| {
                if body.contains("\"USD\"") && body.contains("\"EUR\"") {
                    if body.find("USD") < body.find("EUR") {
                        r#"{"data":{"_entities_0":[{"price":10}],"_entities_1":[{"price":9}]}}"#
                    } else {
                        r#"{"data":{"_entities_0":[{"price":9}],"_entities_1":[{"price":10}]}}"#
                    }
                } else if body.contains("_entities") {
                    r#"{"data":{"_entities":[{"offer":{"__typename":"Offer","id":"7"}}]}}"#
                } else {
                    r#"{"data":{"stores":[{"__typename":"Store","id":"s1","currency":"USD","product":{"__typename":"Product","id":"1"}},{"__typename":"Store","id":"s2","currency":"EUR","product":{"__typename":"Product","id":"1"}}]}}"#
                }
            },
        );
        assert!(
            response.contains(r#""currency":"USD","product":{"offer":{"price":10}}"#)
                && response.contains(r#""currency":"EUR","product":{"offer":{"price":9}}"#),
            "{response}\n{sent:#?}"
        );
    }

    // the same through a nested `Query`: one answer fills both stores' `query`, each gets
    // its own `offer` for its own currency
    #[test]
    fn a_nested_query_answer_gets_each_contexts_value() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
}
type Query @join__type(graph: A) @join__type(graph: B) {
  stores: [Store] @join__field(graph: A)
  offer: Offer @join__field(graph: B)
}
type Store @join__type(graph: A, key: "id") @context(name: "s") {
  id: ID!
  currency: String @join__field(graph: A)
  query: Query @join__field(graph: A)
}
type Offer @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  price: Int @join__field(graph: C, contextArguments: [{context: "s", name: "cur", type: "String", selection: "{ currency }"}])
}
"#;
        let (response, sent) = run_with(
            SDL,
            "{ stores { currency query { offer { price } } } }",
            |body| {
                if body.contains("\"USD\"") && body.contains("\"EUR\"") {
                    if body.find("USD") < body.find("EUR") {
                        r#"{"data":{"_entities_0":[{"price":10}],"_entities_1":[{"price":9}]}}"#
                    } else {
                        r#"{"data":{"_entities_0":[{"price":9}],"_entities_1":[{"price":10}]}}"#
                    }
                } else if body.contains("offer") {
                    r#"{"data":{"offer":{"__typename":"Offer","id":"7"}}}"#
                } else {
                    r#"{"data":{"stores":[{"__typename":"Store","id":"s1","currency":"USD","query":{}},{"__typename":"Store","id":"s2","currency":"EUR","query":{}}]}}"#
                }
            },
        );
        assert!(
            response.contains(r#""currency":"USD","query":{"offer":{"price":10}}"#)
                && response.contains(r#""currency":"EUR","query":{"offer":{"price":9}}"#),
            "{response}\n{sent:#?}"
        );
    }

    // a null a mutation field leaves with no error of its own stops the next field when the
    // response already had errors before the run (a start hook's, authorization's): the null
    // may be theirs
    #[test]
    fn errors_before_the_run_stop_a_mutation() {
        let sdl =
            std::fs::read_to_string("fixture/tests/mutation-stops-on-null.supergraph.graphql")
                .unwrap();
        let planner = PlannerSchemas::new(&sdl).unwrap();
        let query =
            r#"mutation { create(name: "silent") { id isExpensive } double: multiply(by: 2) }"#;
        let program = planner
            .program(
                &input(&parse(query), &[], false),
                None,
                |_| usize::MAX,
                None,
            )
            .unwrap();
        let sent = |errors_before: bool| {
            let mut run = crate::executor::execution::plan::OperationRun::new(
                &program,
                planner.schema(),
                b"{}",
            );
            run.buffers.errors_before = errors_before;
            let (mut out, mut sent) = (Vec::new(), Vec::new());
            while !run.is_done() {
                out.clear();
                run.prepare_ready_requests(&mut out);
                if out.is_empty() {
                    break;
                }
                for prepared in out.drain(..) {
                    let body = String::from_utf8(prepared.body).unwrap();
                    let reply: &'static str = if body.contains("create") {
                        r#"{"data":{"create":null}}"#
                    } else {
                        r#"{"data":{"double":4}}"#
                    };
                    sent.push(body);
                    run.complete(prepared.ticket, bytes::Bytes::from_static(reply.as_bytes()));
                }
            }
            sent.iter().any(|b| b.contains("multiply"))
        };
        assert!(
            sent(false),
            "a null with no error doesn't stop the mutation"
        );
        assert!(!sent(true), "errors before the run stop it");
    }

    // a null `$d` is true for `@defer(if: $d)` only: a repeated mutation field the earlier
    // `@include(if: $d)` turned off still goes out
    #[test]
    fn a_null_defer_variable_keeps_a_repeated_mutation_field() {
        let sdl =
            std::fs::read_to_string("fixture/tests/mutation-stops-on-null.supergraph.graphql")
                .unwrap();
        let planner = PlannerSchemas::new(&sdl).unwrap();
        let query = r#"mutation M($d: Boolean = false, $b: Boolean!) {
            create(name: "x") @include(if: $d) @skip(if: $b) { id }
            createMaybe(name: "y") { id ... @defer(if: $d) { isExpensive } }
            create(name: "x") { id }
        }"#;
        let program = planner
            .program(&input(&parse(query), &[], true), None, |_| usize::MAX, None)
            .unwrap();
        let sent = |variables: &'static [u8]| {
            let mut run = crate::executor::execution::plan::OperationRun::new(
                &program,
                planner.schema(),
                variables,
            );
            let (mut out, mut sent) = (Vec::new(), Vec::new());
            while !run.is_done() {
                out.clear();
                run.prepare_ready_requests(&mut out);
                if out.is_empty() {
                    break;
                }
                for prepared in out.drain(..) {
                    let body = String::from_utf8(prepared.body).unwrap();
                    let reply: &'static str = if body.contains("_entities") {
                        r#"{"data":{"_entities":[{"isExpensive":true}]}}"#
                    } else if body.contains("createMaybe") {
                        r#"{"data":{"createMaybe":{"__typename":"Product","id":"y"}}}"#
                    } else {
                        r#"{"data":{"create":{"__typename":"Product","id":"x"}}}"#
                    };
                    sent.push(body);
                    run.complete(prepared.ticket, bytes::Bytes::from_static(reply.as_bytes()));
                }
            }
            sent
        };
        let creates = |sent: &[String]| {
            sent.iter()
                .filter(|b| b.contains("create(") && !b.contains("createMaybe"))
                .count()
        };
        let off = sent(br#"{"d":false,"b":false}"#);
        assert_eq!(creates(&off), 1, "{off:#?}");
        let null = sent(br#"{"d":null,"b":false}"#);
        assert_eq!(creates(&null), 1, "{null:#?}");
    }

    // a program's first variables are the ones the operation defines, in the same order: a
    // variable's id is its place among the definitions. The rest are the router's own
    // (`none_of`) and undeclared ones.
    #[test]
    fn variable_ids_follow_the_definitions() {
        use crate::executor::introspection::schema::SchemaMetadata;
        use crate::executor::variables::VariableDefinition;
        use crate::query_planner::planner::doc::OpKind;
        use crate::query_planner::planner::extract::extract;

        let path = "fixture/tests/mutation-stops-on-null.supergraph.graphql";
        let state = read_supergraph_state(path);
        let sdl = std::fs::read_to_string(path).unwrap();
        let planner = PlannerSchemas::new(&sdl).unwrap();
        // the variables after the defined ones: whether each is one the router works out
        let check = |query: &str, name: Option<&str>, expected: &[&str]| -> Vec<bool> {
            // hard-coded arguments become variables first, as in normalization
            let client = parse(query);
            let op = client.doc().operation(name).unwrap();
            let root = match op.kind {
                OpKind::Mutation => "Mutation",
                _ => "Query",
            };
            let extracted = extract(client.doc(), op, root, &state).map(|e| parse(&e.text));
            let planned = extracted.as_ref().unwrap_or(&client);
            let definitions = VariableDefinition::of_doc(
                planned.doc(),
                name,
                &SchemaMetadata::default(),
                Default::default(),
            );
            let defined: Vec<&str> = definitions.iter().map(|d| d.name.as_str()).collect();
            assert_eq!(defined, expected, "{query}");
            let planning = PlanningInput {
                name,
                ..input(planned, &[], true)
            };
            let program = planner
                .program(&planning, None, |_| usize::MAX, None)
                .unwrap();
            let (own, rest) = program.vars.split_at(expected.len());
            let ids: Vec<&str> = own.iter().map(|v| &*v.name).collect();
            assert_eq!(ids, expected, "{query}");
            assert!(own.iter().all(|v| v.none_of.is_none()), "{query}");
            rest.iter().map(|v| v.none_of.is_some()).collect()
        };

        // not in the order they're used
        let rest = check(
            "mutation ($n: String!, $by: Int!) { multiply(by: $by) create(name: $n) { id } }",
            None,
            &["n", "by"],
        );
        assert!(rest.is_empty());
        // an unused one keeps its place, a hard-coded argument comes last
        check(
            r#"mutation ($unused: Int, $by: Int!) { create(name: "x") { id } multiply(by: $by) }"#,
            None,
            &["unused", "by", "_v0"],
        );
        // the client's own `$_v0`
        check(
            "mutation ($_v0: Int!) { a: multiply(by: 5) b: multiply(by: $_v0) }",
            None,
            &["_v0", "_v1"],
        );
        // the operation the request picks, not the first one
        check(
            "query A($a: Boolean!) { ping @include(if: $a) } mutation B($x: String!, $y: Int!) { multiply(by: $y) create(name: $x) { id } }",
            Some("B"),
            &["x", "y"],
        );
        let rest = check(
            "mutation ($by: Int!) { ping: __typename @include(if: $nope) multiply(by: $by) }",
            None,
            &["by"],
        );
        assert_eq!(rest, [false], "an undeclared variable comes after");
        let rest = check(
            r#"mutation ($d: Boolean = false, $b: Boolean!) {
                create(name: "x") @include(if: $d) @skip(if: $b) { id }
                createMaybe(name: "y") { id ... @defer(if: $d) { isExpensive } }
                create(name: "x") { id }
            }"#,
            None,
            &["d", "b", "_v0", "_v1"],
        );
        assert!(rest.contains(&true), "the router's own come after");
    }

    // validation rejects an undeclared variable. Past it, one in a condition is never true.
    #[test]
    fn an_undeclared_condition_variable_is_never_true() {
        let sdl = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { a: Int b: Int c: Int }
"#;
        let (response, _) = run_with(
            sdl,
            "{ a b @include(if: $nope) c @skip(if: $nope) }",
            |_| r#"{"data":{"a":1,"b":2,"c":3}}"#,
        );
        assert_eq!(response, r#"{"data":{"a":1,"c":3}}"#);
    }

    // deferred fields of a list the primary part selects too come by the items' key: the
    // subgraph can send the list in another order the second time, a body still lands on
    // its own review
    #[test]
    fn deferred_fields_of_a_shared_list_go_by_key() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { me: User @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  reviews: [Review] @join__field(graph: B)
}
type Review @join__type(graph: B, key: "id") {
  id: ID!
  body: String @join__field(graph: B)
}
"#;
        let planner = PlannerSchemas::new(SDL).unwrap();
        // whichever comes first, however it's spelled, or a sibling `... @defer` has it
        for query in [
            "{ me { id reviews { id } ... @defer { reviews { body } } } }",
            "{ me { id ... @defer { reviews { body } } reviews { id } } }",
            "{ me { id reviews { id } ... @defer { reviews: reviews { body } } } }",
            "{ me { id reviews: reviews { id } ... @defer { reviews { body } } } }",
            "{ me { id ... @defer { reviews { id } } ... @defer { reviews { body } } } }",
        ] {
            shared_list_by_key(&planner, query);
        }
    }

    fn shared_list_by_key(planner: &PlannerSchemas, query: &str) {
        let program = planner
            .program(&input(&parse(query), &[], true), None, |_| usize::MAX, None)
            .unwrap();
        // a block reading its sibling's list waits for that request too
        let pairs = &program.deferred_requests;
        if query.matches("@defer").count() == 2 {
            assert!(
                pairs.iter().any(|a| pairs
                    .iter()
                    .any(|b| a.request == b.request && a.block != b.block)),
                "{pairs:?}"
            );
        }
        let mut run =
            crate::executor::execution::plan::OperationRun::new(&program, planner.schema(), b"{}");
        let (mut out, mut sent) = (Vec::new(), Vec::new());
        while !run.is_done() {
            out.clear();
            run.prepare_ready_requests(&mut out);
            if out.is_empty() {
                break;
            }
            for prepared in out.drain(..) {
                let body = String::from_utf8(prepared.body).unwrap();
                let reply: &'static str = if body.contains("...on Review") {
                    // answered in the order the representations came
                    if body.find(r#""id":"1""#) < body.find(r#""id":"2""#) {
                        r#"{"data":{"_entities":[{"body":"b1"},{"body":"b2"}]}}"#
                    } else {
                        r#"{"data":{"_entities":[{"body":"b2"},{"body":"b1"}]}}"#
                    }
                } else if body.contains("body") {
                    // the list again, the other way around
                    r#"{"data":{"_entities":[{"reviews":[{"body":"b2"},{"body":"b1"}]}]}}"#
                } else if body.contains("_entities") {
                    r#"{"data":{"_entities":[{"reviews":[{"__typename":"Review","id":"1"},{"__typename":"Review","id":"2"}]}]}}"#
                } else {
                    r#"{"data":{"me":{"__typename":"User","id":"u1"}}}"#
                };
                sent.push(body);
                run.complete(prepared.ticket, bytes::Bytes::from_static(reply.as_bytes()));
            }
        }
        use crate::executor::projection::defer::{Incremental, IncrementalFormat};
        let mut parts = Incremental::new(IncrementalFormat::Spec, program.blocks.len(), vec![]);
        let mut payloads = Vec::new();
        while !parts.step(&mut run, None, &mut payloads) {}
        let parts: Vec<String> = payloads
            .into_iter()
            .map(|p| String::from_utf8(p).unwrap())
            .collect();
        let all = parts.concat();
        assert!(
            all.contains(r#""reviews":[{"body":"b1"},{"body":"b2"}]"#),
            "{query}\n{parts:#?}\n{sent:#?}"
        );
    }

    // one `... @defer` written under two type conditions, next to a field the primary part
    // selects under `@include`: each branch's deferred part has the field
    #[test]
    fn deferred_field_in_two_branches_next_to_a_conditional_copy() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
}
type Query @join__type(graph: A) { tops: [Top] @join__field(graph: A) }
type Top @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  kids: [Kid] @join__field(graph: B)
  val: Val @join__field(graph: C)
}
union Kid @join__type(graph: B) @join__unionMember(graph: B, member: "KA") @join__unionMember(graph: B, member: "KB") = KA | KB
type KA @join__type(graph: B) { tops: [Top] }
type KB @join__type(graph: B) { tops: [Top] }
type Val @join__type(graph: C) { x: String y: String }
"#;
        let planner = PlannerSchemas::new(SDL).unwrap();
        let branch = "tops { val @include(if: $c) { x } ... @defer { val { y } } }";
        let query = format!(
            "query($c: Boolean!) {{ tops {{ kids {{ ... on KA {{ {branch} }} ... on KB {{ {branch} }} }} }} }}"
        );
        let parsed = parse(&query);
        let mut planning = input(&parsed, &[], true);
        planning.reuse = true;
        let program = planner
            .program(&planning, None, |_| usize::MAX, None)
            .unwrap();
        // each written `... @defer` is a block, and each waits for the request: else it's
        // sent before the data is in
        assert_eq!(program.blocks.len(), 2);
        for b in 0..2 {
            assert!(
                program.deferred_requests.iter().any(|d| d.block == b),
                "{:?}",
                program.deferred_requests
            );
        }
        let mut run = crate::executor::execution::plan::OperationRun::new(
            &program,
            planner.schema(),
            br#"{"c":false}"#,
        );
        let mut out = Vec::new();
        while !run.is_done() {
            out.clear();
            run.prepare_ready_requests(&mut out);
            if out.is_empty() {
                break;
            }
            for prepared in out.drain(..) {
                let body = String::from_utf8(prepared.body).unwrap();
                // every inner `Top` its own, the branches the other way around in the second
                let reply: String = if body.contains("val") {
                    let n = body.matches(r#""__typename":"Top""#).count();
                    let one = r#"{"val":{"y":"y1"}}"#;
                    format!(r#"{{"data":{{"_entities":[{}]}}}}"#, vec![one; n].join(","))
                } else if body.contains("kids") {
                    let kid = |t: &str, a: u32| {
                        format!(
                            r#"{{"__typename":"{t}","tops":[{{"__typename":"Top","id":"{a}"}},{{"__typename":"Top","id":"{}"}}]}}"#,
                            a + 1
                        )
                    };
                    format!(
                        r#"{{"data":{{"_entities":[{{"kids":[{},{}]}},{{"kids":[{},{}]}}]}}}}"#,
                        kid("KA", 10),
                        kid("KB", 20),
                        kid("KB", 30),
                        kid("KA", 40)
                    )
                } else {
                    r#"{"data":{"tops":[{"__typename":"Top","id":"1"},{"__typename":"Top","id":"2"}]}}"#.into()
                };
                run.complete(prepared.ticket, bytes::Bytes::from(reply));
            }
        }
        use crate::executor::projection::defer::{Incremental, IncrementalFormat};
        let mut parts = Incremental::new(IncrementalFormat::Legacy, program.blocks.len(), vec![]);
        let mut payloads = Vec::new();
        while !parts.step(&mut run, None, &mut payloads) {}
        let all: String = payloads
            .into_iter()
            .map(|p| String::from_utf8(p).unwrap())
            .collect();
        assert_eq!(all.matches(r#""val":{"y":"y1"}"#).count(), 8, "{all}");
    }

    // two `... @defer`s under two type conditions, one labelled: the second's selection goes
    // into the first's fetch, and what the first fetches below it is waited for too, even
    // when it comes last
    #[test]
    fn deferred_part_waits_for_what_a_sibling_fetches_below_the_shared_field() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
  D @join__graph(name: "d", url: "")
}
type Query @join__type(graph: A) { tops: [Top] @join__field(graph: A) }
type Top @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  kids: [Kid] @join__field(graph: B)
  val: Val @join__field(graph: C)
}
union Kid @join__type(graph: B) @join__unionMember(graph: B, member: "KA") @join__unionMember(graph: B, member: "KB") = KA | KB
type KA @join__type(graph: B) { tops: [Top] }
type KB @join__type(graph: B) { tops: [Top] }
type Val @join__type(graph: C) { x: String w: W }
type W @join__type(graph: C, key: "id") @join__type(graph: D, key: "id") {
  id: ID!
  z: String @join__field(graph: D)
}
"#;
        let planner = PlannerSchemas::new(SDL).unwrap();
        let branch = |label: &str| {
            format!("tops {{ val @include(if: $c) {{ x }} ... @defer{label} {{ val {{ w {{ z }} }} }} }}")
        };
        let query = format!(
            "query($c: Boolean!) {{ tops {{ kids {{ ... on KA {{ {} }} ... on KB {{ {} }} }} }} }}",
            branch(r#"(label: "a")"#),
            branch("")
        );
        let parsed = parse(&query);
        let mut planning = input(&parsed, &[], true);
        planning.reuse = true;
        let program = planner
            .program(&planning, None, |_| usize::MAX, None)
            .unwrap();
        let mut run = crate::executor::execution::plan::OperationRun::new(
            &program,
            planner.schema(),
            br#"{"c":false}"#,
        );
        use crate::executor::projection::defer::{Incremental, IncrementalFormat};
        let mut parts = Incremental::new(IncrementalFormat::Legacy, program.blocks.len(), vec![]);
        let (mut out, mut held, mut payloads) = (Vec::new(), Vec::new(), Vec::new());
        let reply = |body: &str| -> String {
            let n = body.matches(r#""__typename":"#).count();
            let list =
                |one: &str| format!(r#"{{"data":{{"_entities":[{}]}}}}"#, vec![one; n].join(","));
            if body.contains("...on W") {
                list(r#"{"z":"z1"}"#)
            } else if body.contains("val") {
                list(r#"{"val":{"w":{"__typename":"W","id":"w1"}}}"#)
            } else if body.contains("kids") {
                r#"{"data":{"_entities":[{"kids":[{"__typename":"KA","tops":[{"__typename":"Top","id":"1"}]},{"__typename":"KB","tops":[{"__typename":"Top","id":"2"}]}]}]}}"#.into()
            } else {
                r#"{"data":{"tops":[{"__typename":"Top","id":"0"}]}}"#.into()
            }
        };
        // `W`'s requests answer last, after a part had its chance to go out
        let (mut released, mut finished) = (false, false);
        while !run.is_done() {
            out.clear();
            run.prepare_ready_requests(&mut out);
            if out.is_empty() {
                if held.is_empty() {
                    break;
                }
                released = true;
                out.append(&mut held);
            }
            for prepared in out.drain(..) {
                let body = String::from_utf8(prepared.body.clone()).unwrap();
                if body.contains("...on W") && !released {
                    held.push(prepared);
                    continue;
                }
                run.complete(prepared.ticket, bytes::Bytes::from(reply(&body)));
                finished = parts.step(&mut run, None, &mut payloads);
            }
        }
        while !finished {
            finished = parts.step(&mut run, None, &mut payloads);
        }
        let all: String = payloads
            .into_iter()
            .map(|p| String::from_utf8(p).unwrap())
            .collect();
        assert_eq!(all.matches(r#""z":"z1""#).count(), 2, "{all}");
    }

    /// `query` run with multipart parts. `reply` answers each request; the ones `hold` picks
    /// only once nothing else is left, after the parts had their chance to go out (their
    /// payloads start with `BEFORE:`, the rest with `AFTER:`). An `_entities` error in a reply
    /// goes to each place that entity went, as `subgraph_errors` does. Also gives the request
    /// texts
    fn held_run(
        sdl: &str,
        query: &str,
        hold: impl Fn(&str) -> bool,
        reply: impl Fn(&str) -> String,
    ) -> (Vec<String>, Vec<String>) {
        use crate::executor::projection::defer::{Incremental, IncrementalFormat};
        let planner = PlannerSchemas::new(sdl).unwrap();
        let parsed = parse(query);
        let program = planner
            .program(&input(&parsed, &[], true), None, |_| usize::MAX, None)
            .unwrap();
        let mut run =
            crate::executor::execution::plan::OperationRun::new(&program, planner.schema(), b"{}");
        let mut parts = Incremental::new(IncrementalFormat::Spec, program.blocks.len(), vec![]);
        let (mut out, mut held, mut payloads) = (Vec::new(), Vec::new(), Vec::new());
        let (mut log, mut sent) = (Vec::new(), Vec::new());
        let (mut released, mut finished) = (false, false);
        while !run.is_done() {
            out.clear();
            run.prepare_ready_requests(&mut out);
            if out.is_empty() {
                if held.is_empty() {
                    break;
                }
                for _ in 0..5 {
                    finished = parts.step(&mut run, None, &mut payloads);
                }
                for p in payloads.drain(..) {
                    log.push(format!("BEFORE: {}", String::from_utf8(p).unwrap()));
                }
                released = true;
                out.append(&mut held);
            }
            for prepared in out.drain(..) {
                let body = String::from_utf8(prepared.body.clone()).unwrap();
                let held_one = hold(&body);
                if held_one && !released {
                    held.push(prepared);
                    continue;
                }
                let text = reply(&body);
                sent.push(body);
                let (ticket, request) = (prepared.ticket, run.request_of(prepared.ticket));
                run.complete(ticket, bytes::Bytes::from(text.clone()));
                if let Some(at) = text.find(r#""_entities","#) {
                    let i = text[at + 12..].split(',').next().unwrap().parse().unwrap();
                    for path in run
                        .entity_target_paths(ticket, "_entities", i)
                        .unwrap_or_default()
                    {
                        let segs: Vec<String> = path
                            .iter()
                            .map(|s| match s {
                                crate::executor::execution::plan::PathSeg::Key(k) => {
                                    format!("\"{k}\"")
                                }
                                crate::executor::execution::plan::PathSeg::Index(i) => {
                                    i.to_string()
                                }
                            })
                            .collect();
                        let e =
                            format!(r#"{{"message":"boom","path":[{},"name"]}}"#, segs.join(","));
                        run.error(e.as_bytes());
                    }
                }
                parts.take_errors(&mut run, Some(request));
                finished = parts.step(&mut run, None, &mut payloads);
            }
        }
        while !finished {
            finished = parts.step(&mut run, None, &mut payloads);
        }
        for p in payloads.drain(..) {
            log.push(format!("AFTER: {}", String::from_utf8(p).unwrap()));
        }
        (log, sent)
    }

    // A has users and cards, B has `User.name`
    const USER_NAMES: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) {
  user(id: ID!): User @join__field(graph: A)
  local: Card @join__field(graph: A)
  remote: User @join__field(graph: A)
}
type Card @join__type(graph: A) { id: ID name: String }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  name: String @join__field(graph: B)
}
"#;

    /// A's users 1 and 2 as `a` and `b`, or B's names in order
    fn two_users(body: &str) -> String {
        if !body.contains("_entities") {
            return r#"{"data":{"a":{"__typename":"User","id":"1"},"b":{"__typename":"User","id":"2"}}}"#.into();
        }
        let n = body.matches(r#""__typename":"User""#).count();
        let items: Vec<String> = (0..n).map(|i| format!(r#"{{"name":"n{i}"}}"#)).collect();
        format!(r#"{{"data":{{"_entities":[{}]}}}}"#, items.join(","))
    }

    fn is_entities(body: &str) -> bool {
        body.contains("_entities")
    }

    // the same `@defer` under two aliases, as a spread or written again (with another space):
    // one request for both names, and each part waits for it
    #[test]
    fn repeated_deferred_fragment_under_two_aliases_waits_for_its_data() {
        for q in [
            r#"{ a: user(id: "1") { id ...N @defer } b: user(id: "2") { id ...N @defer } } fragment N on User { name }"#,
            r#"{ a: user(id: "1") { id ... @defer(if:true) { name } } b: user(id: "2") { id ... @defer(if: true) { name } } }"#,
            r#"{ a: user(id: "1") { id ... @defer { name } } b: user(id: "2") { id ... @defer { name } } }"#,
        ] {
            let (log, sent) = held_run(USER_NAMES, q, is_entities, two_users);
            let all = log.join("\n");
            assert_eq!(sent.len(), 2, "{q}: {sent:#?}");
            // nothing deferred goes out before B answers
            let mut early = log.iter().filter(|l| l.starts_with("BEFORE"));
            assert!(early.all(|l| !l.contains("incremental")), "{q}: {all}");
            assert!(
                all.contains(r#""name":"n0""#) && all.contains(r#""name":"n1""#),
                "{q}: {all}"
            );
            assert!(!all.contains("null"), "{q}: {all}");
        }
    }

    // a keyless `Card`'s deferred `name` is in A's request: its part doesn't wait for B,
    // which only the user's part needs
    #[test]
    fn deferred_part_read_from_the_primary_request_doesnt_wait_for_another_parts() {
        let q = "{ local { id ... @defer { name } } remote { id ... @defer { name } } }";
        let (log, _) = held_run(USER_NAMES, q, is_entities, |body| {
            if is_entities(body) {
                r#"{"data":{"_entities":[{"name":"Bob"}]}}"#.into()
            } else {
                r#"{"data":{"local":{"id":"1","name":"Alice"},"remote":{"__typename":"User","id":"2"}}}"#.into()
            }
        });
        let before: Vec<&String> = log.iter().filter(|l| l.starts_with("BEFORE")).collect();
        assert!(before.iter().any(|l| l.contains("Alice")), "{log:#?}");
        assert!(before.iter().all(|l| !l.contains("Bob")), "{log:#?}");
    }

    // the plain part gets `Big`'s and `Small`'s `owner` from B, for a pet A gives it. A `Tiny`'s
    // pet comes with the deferred parts, so its `owner` does too: both wait for that request
    #[test]
    fn deferred_part_waits_for_its_own_request_when_another_type_has_the_field_first() {
        let sdl = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
}
type Query @join__type(graph: A) { box: Box @join__field(graph: A) }
interface Box @join__type(graph: A) { pet: Pet }
type Big implements Box @join__implements(graph: A, interface: "Box") @join__type(graph: A, key: "id") { id: ID! pet: Pet }
type Small implements Box @join__implements(graph: A, interface: "Box") @join__type(graph: A, key: "id") { id: ID! pet: Pet }
type Tiny implements Box @join__implements(graph: A, interface: "Box") @join__type(graph: A, key: "id") { id: ID! pet: Pet }
type Pet @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  tag: String @join__field(graph: A)
  owner: Owner! @join__field(graph: B)
}
type Owner @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  age: Int! @join__field(graph: C)
}
"#;
        let q = "{ box {
            ... on Tiny @defer { pet { tag owner { age } } }
            ... on Tiny @defer { pet { tag owner { id } } }
            ... on Big { pet { owner { id } } }
            ... on Small { pet { owner { age } } }
        } }";
        let is_owner = |body: &str| body.contains("...on Pet{");
        let (log, _) = held_run(sdl, q, is_owner, |body| {
            if is_owner(body) {
                r#"{"data":{"_entities":[{"owner":{"__typename":"Owner","id":"o1"}}]}}"#.into()
            } else if body.contains("...on Owner{") {
                r#"{"data":{"_entities":[{"age":7}]}}"#.into()
            } else if is_entities(body) {
                r#"{"data":{"_entities":[{"pet":{"__typename":"Pet","id":"p1","tag":"t"}}]}}"#
                    .into()
            } else {
                r#"{"data":{"box":{"__typename":"Tiny","id":"b1"}}}"#.into()
            }
        });
        let all = log.join("\n");
        assert!(!all.contains("errors"), "{all}");
        assert!(
            all.contains(r#""id":"o1""#) && all.contains(r#""age":7"#),
            "{all}"
        );
    }

    // B fails on user 2: the error goes to `b`'s part, at `b`'s path
    #[test]
    fn error_of_a_shared_deferred_request_goes_to_its_own_part() {
        let q = r#"{ a: user(id:"1") { id ... @defer { name } } b: user(id:"2") { id ... @defer { name } } }"#;
        let (log, _) = held_run(USER_NAMES, q, is_entities, |body| {
            if !is_entities(body) {
                return two_users(body);
            }
            r#"{"data":{"_entities":[{"name":"n0"},{"name":null}]},"errors":[{"message":"boom","path":["_entities",1,"name"]}]}"#.into()
        });
        let all = log.join("\n");
        assert!(all.contains(r#""path":["b","name"]"#), "{all}");
    }

    // the same, with B answering before C's `slow` does: the parts aren't announced yet when
    // B's error comes in
    #[test]
    fn error_of_a_shared_deferred_request_goes_to_its_own_part_before_the_parts_are_out() {
        let sdl = USER_NAMES
            .replace(
                r#"B @join__graph(name: "b", url: "")"#,
                r#"B @join__graph(name: "b", url: "") C @join__graph(name: "c", url: "")"#,
            )
            .replace(
                "type Query @join__type(graph: A) {",
                "type Query @join__type(graph: A) @join__type(graph: C) {\n  slow: String @join__field(graph: C)",
            );
        let q = r#"{ slow a: user(id:"1") { id ... @defer { name } } b: user(id:"2") { id ... @defer { name } } }"#;
        let is_slow = |body: &str| body.contains("slow");
        let (log, _) = held_run(&sdl, q, is_slow, |body| {
            if is_slow(body) {
                return r#"{"data":{"slow":"s"}}"#.into();
            }
            if !is_entities(body) {
                return two_users(body);
            }
            r#"{"data":{"_entities":[{"name":"n0"},{"name":null}]},"errors":[{"message":"boom","path":["_entities",1,"name"]}]}"#.into()
        });
        let all = log.join("\n");
        assert!(all.contains(r#""path":["b","name"]"#), "{all}");
        assert_eq!(all.matches("boom").count(), 1, "{all}");
    }

    // a nested `@defer` with the same root list as the one it's in but other fields: one read
    // of the list, the names by the users' keys, so each user gets their own
    #[test]
    fn nested_defer_with_the_same_root_list_reads_it_once() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { ping: String users: [User] }
type User @join__type(graph: A, key: "id") { id: ID! name: String }
"#;
        let q = "{ ping ... @defer { users { id } ... @defer { users { name } } } }";
        assert_eq!(reads(&request_texts(SDL, q), "users"), 1);
        let (log, sent) = held_run(
            SDL,
            q,
            |_| false,
            |body| {
                if body.contains("_entities") {
                    // by key, whatever order they're asked in
                    let names: Vec<&str> = body
                        .match_indices(r#""id":""#)
                        .map(|(at, _)| {
                            if body[at + 6..].starts_with('1') {
                                r#"{"name":"Alice"}"#
                            } else {
                                r#"{"name":"Bob"}"#
                            }
                        })
                        .collect();
                    format!(r#"{{"data":{{"_entities":[{}]}}}}"#, names.join(","))
                } else if body.contains("users") && !body.contains("id") {
                    // another read of the list comes back the other way around
                    r#"{"data":{"users":[{"name":"Bob"},{"name":"Alice"}]}}"#.into()
                } else if body.contains("users") {
                    r#"{"data":{"users":[{"__typename":"User","id":"1"},{"__typename":"User","id":"2"}]}}"#.into()
                } else {
                    r#"{"data":{"ping":"pong"}}"#.into()
                }
            },
        );
        let all = log.join("\n");
        assert_eq!(
            sent.iter().filter(|b| b.contains("users")).count(),
            1,
            "{sent:#?}"
        );
        assert!(
            all.contains(r#"[{"name":"Alice"},{"name":"Bob"}]"#),
            "{all}"
        );
    }

    // a nested `@defer` with the same root field as the one it's in: one set of requests,
    // read by both parts, and neither goes out before the data
    #[test]
    fn nested_defer_with_the_same_root_field_reads_the_outer_parts_requests() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  C @join__graph(name: "c", url: "")
}
type Query @join__type(graph: A) @join__type(graph: C) {
  node: Query @join__field(graph: A)
  cField(x: Int): String @join__field(graph: C)
}
"#;
        let planner = PlannerSchemas::new(SDL).unwrap();
        // and the same with the field in the primary part too
        for query in [
            "{ ... @defer { a0: node { cField(x: 7) } ... @defer { a0: node { cField(x: 7) } } } }",
            "{ a0: node { cField(x: 7) } ... @defer { a0: node { cField(x: 7) } ... @defer { a0: node { cField(x: 7) } } } }",
        ] {
        let parsed = parse(query);
        let mut planning = input(&parsed, &[], true);
        planning.reuse = true;
        let program = planner.program(&planning, None, |_| usize::MAX, None).unwrap();
        let mut run = crate::executor::execution::plan::OperationRun::new(&program, planner.schema(), b"{}");
        use crate::executor::projection::defer::{Incremental, IncrementalFormat};
        let mut parts = Incremental::new(IncrementalFormat::Legacy, program.blocks.len(), vec![]);
        let (mut out, mut held, mut payloads) = (Vec::new(), Vec::new(), Vec::new());
        let reply = |body: &str| -> &'static str {
            if body.contains("cField") {
                r#"{"data":{"cField":"v"}}"#
            } else {
                r#"{"data":{"a0":{"__typename":"Query"}}}"#
            }
        };
        // `cField` answers last, after a part had its chance to go out
        let (mut released, mut finished, mut sent) = (false, false, 0);
        while !run.is_done() {
            out.clear();
            run.prepare_ready_requests(&mut out);
            if out.is_empty() {
                if held.is_empty() {
                    break;
                }
                released = true;
                out.append(&mut held);
            }
            for prepared in out.drain(..) {
                let body = String::from_utf8(prepared.body.clone()).unwrap();
                if body.contains("cField") && !released {
                    held.push(prepared);
                    continue;
                }
                sent += 1;
                run.complete(prepared.ticket, bytes::Bytes::from(reply(&body)));
                finished = parts.step(&mut run, None, &mut payloads);
            }
        }
        while !finished {
            finished = parts.step(&mut run, None, &mut payloads);
        }
        let all: String = payloads
            .into_iter()
            .map(|p| String::from_utf8(p).unwrap())
            .collect();
        assert_eq!(sent, 2, "{all}");
        // the nested part has nothing new: the outer one sent `a0` already
        assert_eq!(all.matches(r#""cField":"v""#).count(), 1, "{all}");
        assert!(!all.contains("null"), "{all}");
        }
    }

    // two sibling `... @defer`s with the same root field: the second reads the first one's
    // requests, and neither goes out before them
    #[test]
    fn sibling_defers_with_the_same_root_field_share_requests() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { users: [User] @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  name: String @join__field(graph: B)
}
"#;
        let planner = PlannerSchemas::new(SDL).unwrap();
        let parsed = parse(
            "query($c: Boolean!) { users @skip(if: $c) { name } ... @defer { users { name } } ... @defer { users { name } } }",
        );
        let mut planning = input(&parsed, &[], true);
        planning.reuse = true;
        let program = planner
            .program(&planning, None, |_| usize::MAX, None)
            .unwrap();
        let mut run = crate::executor::execution::plan::OperationRun::new(
            &program,
            planner.schema(),
            br#"{"c":true}"#,
        );
        use crate::executor::projection::defer::{Incremental, IncrementalFormat};
        let mut parts = Incremental::new(IncrementalFormat::Legacy, program.blocks.len(), vec![]);
        let (mut out, mut held, mut payloads) = (Vec::new(), Vec::new(), Vec::new());
        let reply = |body: &str| -> &'static str {
            if body.contains("_entities") {
                r#"{"data":{"_entities":[{"name":"n0"},{"name":"n1"}]}}"#
            } else {
                r#"{"data":{"users":[{"__typename":"User","id":"0"},{"__typename":"User","id":"1"}]}}"#
            }
        };
        // `name` answers last, after a part had its chance to go out
        let (mut released, mut finished, mut sent) = (false, false, 0);
        while !run.is_done() {
            out.clear();
            run.prepare_ready_requests(&mut out);
            if out.is_empty() {
                if held.is_empty() {
                    break;
                }
                released = true;
                out.append(&mut held);
            }
            for prepared in out.drain(..) {
                let body = String::from_utf8(prepared.body.clone()).unwrap();
                if body.contains("_entities") && !released {
                    held.push(prepared);
                    continue;
                }
                sent += 1;
                run.complete(prepared.ticket, bytes::Bytes::from(reply(&body)));
                finished = parts.step(&mut run, None, &mut payloads);
            }
        }
        while !finished {
            finished = parts.step(&mut run, None, &mut payloads);
        }
        let all: String = payloads
            .into_iter()
            .map(|p| String::from_utf8(p).unwrap())
            .collect();
        assert!(sent <= 3, "{sent} requests: {all}");
        assert_eq!(all.matches(r#""name":"n0""#).count(), 1, "{all}");
        assert!(!all.contains("null"), "{all}");
    }

    // a null item in `[User!]` nulls `users` in the primary part: a deferred part that
    // selects `users` again doesn't send the list with the null in it
    #[test]
    fn deferred_part_keeps_a_list_an_earlier_part_nulled() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { users: [User!] @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  score: Int @join__field(graph: B)
}
"#;
        let planner = PlannerSchemas::new(SDL).unwrap();
        let query = "{ users { score } ... @defer { users { id } } }";
        let program = planner
            .program(&input(&parse(query), &[], true), None, |_| usize::MAX, None)
            .unwrap();
        let mut run =
            crate::executor::execution::plan::OperationRun::new(&program, planner.schema(), b"{}");
        let mut out = Vec::new();
        while !run.is_done() {
            out.clear();
            run.prepare_ready_requests(&mut out);
            if out.is_empty() {
                break;
            }
            for prepared in out.drain(..) {
                let body = String::from_utf8(prepared.body).unwrap();
                let reply = if body.contains("score") {
                    r#"{"data":{"_entities":[{"score":1},{"score":2}]}}"#
                } else {
                    r#"{"data":{"users":[{"__typename":"User","id":"1"},{"__typename":"User","id":"2"},null]}}"#
                };
                run.complete(prepared.ticket, bytes::Bytes::from_static(reply.as_bytes()));
            }
        }
        use crate::executor::projection::defer::{Incremental, IncrementalFormat};
        let mut parts = Incremental::new(IncrementalFormat::Legacy, program.blocks.len(), vec![]);
        let mut payloads = Vec::new();
        while !parts.step(&mut run, None, &mut payloads) {}
        let parts: Vec<String> = payloads
            .into_iter()
            .map(|p| String::from_utf8(p).unwrap())
            .collect();
        assert!(parts[0].contains(r#""users":null"#), "{parts:#?}");
        assert!(!parts.concat().contains(r#""users":["#), "{parts:#?}");
    }

    // two entities with the same key but different required lists are two representations:
    // a list's length never hashes like the cell after it
    #[test]
    fn different_required_lists_are_different_representations() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { ps: [P] @join__field(graph: A) }
type P @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  flags: [[Boolean]] @join__field(graph: A) @join__field(graph: B, external: true)
  score: Int @join__field(graph: B, requires: "flags")
}
"#;
        let (_, sent) = run_with(SDL, "{ ps { score } }", |body| {
            if body.contains("_entities") {
                r#"{"data":{"_entities":[{"score":1},{"score":2}]}}"#
            } else {
                r#"{"data":{"ps":[{"__typename":"P","id":"1","flags":[null,[null,null,null,null]]},{"__typename":"P","id":"1","flags":[[null,null,null,null],null]}]}}"#
            }
        });
        let entities: Vec<&String> = sent.iter().filter(|b| b.contains("_entities")).collect();
        assert_eq!(entities.len(), 1, "{sent:#?}");
        assert_eq!(
            entities[0].matches("\"flags\"").count(),
            2,
            "{}",
            entities[0]
        );
    }

    // a mutation field the document repeats is one field at its first place: what the later
    // one asks for from another subgraph comes before the next fields run, and a null that
    // takes `data` out stops them
    #[test]
    fn a_repeated_mutation_field_finishes_before_the_next() {
        const SDL: &str = r#"
schema { query: Query mutation: Mutation }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { ok: Boolean }
type Mutation @join__type(graph: A) @join__type(graph: B) {
  create: User! @join__field(graph: A)
  otherA: Int @join__field(graph: A)
  otherB: Int @join__field(graph: B)
}
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  secret: String! @join__field(graph: B)
}
"#;
        let query = "mutation { create { id } otherA otherB create { secret } }";
        let answer = |secret: &'static str| {
            move |body: &str| -> &'static str {
                if body.contains("_entities") {
                    secret
                } else if body.contains("create") {
                    r#"{"data":{"create":{"__typename":"User","id":"1"}}}"#
                } else if body.contains("otherA") {
                    r#"{"data":{"otherA":1}}"#
                } else {
                    r#"{"data":{"otherB":2}}"#
                }
            }
        };
        let (response, sent) = run_with(
            SDL,
            query,
            answer(r#"{"data":{"_entities":[{"secret":"s"}]}}"#),
        );
        let order: Vec<&str> = sent
            .iter()
            .map(|b| {
                ["_entities", "create", "otherA", "otherB"]
                    .into_iter()
                    .find(|k| b.contains(k))
                    .unwrap()
            })
            .collect();
        assert_eq!(
            order,
            ["create", "_entities", "otherA", "otherB"],
            "{sent:#?}"
        );
        assert!(response.contains(r#""otherB":2"#), "{response}");
        let (response, sent) = run_with(
            SDL,
            query,
            answer(r#"{"data":{"_entities":[{"secret":null}]},"errors":[{"message":"no"}]}"#),
        );
        assert!(
            !sent.iter().any(|b| b.contains("other")),
            "{response}\n{sent:#?}"
        );
    }

    // the later copy in an `@include` fragment goes to the first place too, under the
    // fragment's condition: `reset` waits for `secret`, and a null that takes `data` out
    // stops it
    #[test]
    fn a_repeated_mutation_field_in_a_conditional_fragment_finishes_before_the_next() {
        const SDL: &str = r#"
schema { query: Query mutation: Mutation }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { ok: Boolean }
type Mutation @join__type(graph: A) {
  create: User! @join__field(graph: A)
  reset: Boolean! @join__field(graph: A)
}
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  secret: String! @join__field(graph: B)
}
"#;
        let query = "mutation($read: Boolean!) { create { id } reset ... on Mutation @include(if: $read) { create { secret } } }";
        let answer = |secret: &'static str| {
            move |body: &str| -> &'static str {
                if body.contains("_entities") {
                    secret
                } else if body.contains("reset") {
                    r#"{"data":{"reset":true}}"#
                } else {
                    r#"{"data":{"create":{"__typename":"User","id":"1"}}}"#
                }
            }
        };
        let vars = br#"{"read":true}"#;
        let ok = r#"{"data":{"_entities":[{"secret":"s"}]}}"#;
        let (response, sent) = run_with_vars(SDL, query, vars, answer(ok));
        let order: Vec<&str> = sent
            .iter()
            .map(|b| {
                ["_entities", "reset", "create"]
                    .into_iter()
                    .find(|k| b.contains(k))
                    .unwrap()
            })
            .collect();
        assert_eq!(order, ["create", "_entities", "reset"], "{sent:#?}");
        assert!(response.contains(r#""reset":true"#), "{response}");
        let failed = r#"{"data":{"_entities":[{"secret":null}]},"errors":[{"message":"no"}]}"#;
        let (response, sent) = run_with_vars(SDL, query, vars, answer(failed));
        assert!(
            !sent.iter().any(|b| b.contains("reset")),
            "{response}\n{sent:#?}"
        );
    }

    const REPEATED_CREATE: &str = r#"
schema { query: Query mutation: Mutation }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { ok: Boolean }
type Mutation @join__type(graph: A) {
  create: User! @join__field(graph: A)
  otherA: Int @join__field(graph: A)
  otherA2: Int @join__field(graph: A)
}
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  name: String! @join__field(graph: A)
  secret: String! @join__field(graph: B)
}
"#;

    /// Which of `keys` each sent body is, by the first one it contains
    fn sent_order<'a>(sent: &[String], keys: &[&'a str]) -> Vec<&'a str> {
        sent.iter()
            .map(|b| *keys.iter().find(|k| b.contains(*k)).unwrap_or(&"?"))
            .collect()
    }

    // the same fragment spread twice, once under `@include`: the plain spread still asks for
    // `secret` when `$a` is false, and `otherA` waits for it
    #[test]
    fn a_mutation_field_spread_twice_keeps_the_unconditional_copy() {
        let query = "mutation($a: Boolean!) { create { id } ...F @include(if: $a) ...F otherA } fragment F on Mutation { create { secret } }";
        let answer = |secret: &'static str| {
            move |body: &str| -> &'static str {
                if body.contains("_entities") {
                    secret
                } else if body.contains("create") {
                    r#"{"data":{"create":{"__typename":"User","id":"1"}}}"#
                } else {
                    r#"{"data":{"otherA":1}}"#
                }
            }
        };
        let vars = br#"{"a":false}"#;
        let ok = r#"{"data":{"_entities":[{"secret":"s"}]}}"#;
        let (response, sent) = run_with_vars(REPEATED_CREATE, query, vars, answer(ok));
        let order = sent_order(&sent, &["_entities", "create", "otherA"]);
        assert_eq!(order, ["create", "_entities", "otherA"], "{sent:#?}");
        assert!(response.contains(r#""secret":"s""#), "{response}");
        let failed = r#"{"data":{"_entities":[{"secret":null}]},"errors":[{"message":"no"}]}"#;
        let (response, sent) = run_with_vars(REPEATED_CREATE, query, vars, answer(failed));
        assert!(
            !sent.iter().any(|b| b.contains("otherA")),
            "{response}\n{sent:#?}"
        );
    }

    // `create` first runs at its second copy (`$a` false, `$b` true): the plain copy's
    // `secret` goes there too, fetched once, before `otherA2`
    #[test]
    fn a_repeated_mutation_field_at_a_later_place_finishes_before_the_next() {
        let query = "mutation($a: Boolean!, $b: Boolean!) { create @include(if: $a) { id } otherA create @include(if: $b) { id } otherA2 create { secret } }";
        let answer = |secret: &'static str| {
            move |body: &str| -> &'static str {
                if body.contains("_entities") {
                    secret
                } else if body.contains("otherA2") {
                    r#"{"data":{"otherA2":2}}"#
                } else if body.contains("otherA") {
                    r#"{"data":{"otherA":1,"create":{"__typename":"User","id":"1"}}}"#
                } else {
                    r#"{"data":{}}"#
                }
            }
        };
        let vars = br#"{"a":false,"b":true}"#;
        let ok = r#"{"data":{"_entities":[{"secret":"s"}]}}"#;
        let (response, sent) = run_with_vars(REPEATED_CREATE, query, vars, answer(ok));
        let order: Vec<&str> = sent_order(&sent, &["_entities", "otherA2", "otherA"])
            .into_iter()
            .filter(|k| *k != "?")
            .collect();
        assert_eq!(order, ["otherA", "_entities", "otherA2"], "{sent:#?}");
        assert!(response.contains(r#""secret":"s""#), "{response}");
        let failed = r#"{"data":{"_entities":[{"secret":null}]},"errors":[{"message":"no"}]}"#;
        let (response, sent) = run_with_vars(REPEATED_CREATE, query, vars, answer(failed));
        assert!(
            !sent.iter().any(|b| b.contains("otherA2")),
            "{response}\n{sent:#?}"
        );
    }

    // a field below a mutation field that several subgraphs own: its owner is picked
    // before the next mutation field, which then waits for it
    #[test]
    fn a_shared_field_below_a_mutation_field_finishes_before_the_next() {
        const SDL: &str = r#"
schema { query: Query mutation: Mutation }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
}
type Query @join__type(graph: A) { ok: Boolean }
type Mutation @join__type(graph: A) {
  m1: User! @join__field(graph: A)
  m2: Int @join__field(graph: A)
}
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  sharedField: String! @join__field(graph: B) @join__field(graph: C)
}
"#;
        let query = "mutation { m1 { id sharedField } m2 }";
        let answer = |shared: &'static str| {
            move |body: &str| -> &'static str {
                if body.contains("_entities") {
                    shared
                } else if body.contains("m2") {
                    r#"{"data":{"m2":2}}"#
                } else {
                    r#"{"data":{"m1":{"__typename":"User","id":"1"}}}"#
                }
            }
        };
        let ok = r#"{"data":{"_entities":[{"sharedField":"s"}]}}"#;
        let (response, sent) = run_with(SDL, query, answer(ok));
        let order = sent_order(&sent, &["_entities", "m2", "m1"]);
        assert_eq!(order, ["m1", "_entities", "m2"], "{sent:#?}");
        assert!(response.contains(r#""sharedField":"s""#), "{response}");
        let failed = r#"{"data":{"_entities":[{"sharedField":null}]},"errors":[{"message":"no"}]}"#;
        let (response, sent) = run_with(SDL, query, answer(failed));
        assert!(
            !sent.iter().any(|b| b.contains("m2")),
            "{response}\n{sent:#?}"
        );
    }

    // a field below a mutation field planned again in the second pass (two type conditions
    // ask for `v` with other arguments): its fetch lands after `m2`'s in the plan, in the same
    // wave, and the scheduler still holds `m2` until it's in
    #[test]
    fn a_second_pass_fetch_below_a_mutation_field_finishes_before_the_next() {
        const SDL: &str = r#"
schema { query: Query mutation: Mutation }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { ok: Boolean }
type Mutation @join__type(graph: A) {
  m1: Node! @join__field(graph: A)
  m2: Int @join__field(graph: A)
}
interface Node @join__type(graph: A) { id: ID! }
type User implements Node @join__implements(graph: A, interface: "Node") @join__type(graph: A, key: "id") {
  id: ID!
  profile: Profile! @join__field(graph: A)
}
type Admin implements Node @join__implements(graph: A, interface: "Node") @join__type(graph: A, key: "id") {
  id: ID!
  profile: Profile! @join__field(graph: A)
}
type Profile @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  f(a: Int): String! @join__field(graph: B)
}
"#;
        let query = "mutation { m1 { ... on User { profile { v: f(a: 1) } } ... on Admin { profile { v: f(a: 2) } } } m2 }";
        let answer = |v: &'static str| {
            move |body: &str| -> &'static str {
                if body.contains("_entities") {
                    v
                } else if body.contains("m2") {
                    r#"{"data":{"m2":2}}"#
                } else {
                    r#"{"data":{"m1":{"__typename":"User","profile":{"__typename":"Profile","id":"p"}}}}"#
                }
            }
        };
        let ok = r#"{"data":{"_e0":[{"v":"s"}],"_e1":[]}}"#;
        let (response, sent) = run_with(SDL, query, answer(ok));
        let order = sent_order(&sent, &["_entities", "m2", "m1"]);
        assert_eq!(order, ["m1", "_entities", "m2"], "{sent:#?}");
        assert!(response.contains(r#""v":"s""#), "{response}");
        let failed = r#"{"data":{"_e0":[{"v":null}],"_e1":[]},"errors":[{"message":"no"}]}"#;
        let (response, sent) = run_with(SDL, query, answer(failed));
        assert!(
            !sent.iter().any(|b| b.contains("m2")),
            "{response}\n{sent:#?}"
        );
    }

    // one entity at `a` and `b` (one `_entities` item for both): `a.profile.x` and
    // `b.profile.x` are other fields, each keeps its own
    #[test]
    fn a_shared_entity_keeps_each_places_nested_fields() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
}
type Query @join__type(graph: A) { a: User b: User }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  profile: Profile @join__field(graph: B)
}
type Profile @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  firstName: String @join__field(graph: C)
  lastName: String @join__field(graph: C)
}
"#;
        let (response, sent) = run_with(
            SDL,
            "{ a { id profile { x: firstName } } b { id profile { x: lastName } } }",
            |body| {
                if body.contains("_e0") {
                    r#"{"data":{"_e0":[{"x":"Alice"}],"_e1":[{"x":"Smith"}]}}"#
                } else if body.contains("_entities") {
                    r#"{"data":{"_entities":[{"profile":{"__typename":"Profile","id":"p1"}}]}}"#
                } else {
                    r#"{"data":{"a":{"__typename":"User","id":"1"},"b":{"__typename":"User","id":"1"}}}"#
                }
            },
        );
        assert_eq!(
            response,
            r#"{"data":{"a":{"id":"1","profile":{"x":"Alice"}},"b":{"id":"1","profile":{"x":"Smith"}}}}"#,
            "{sent:#?}"
        );
    }

    // `[String]` and `[[String]]` under one name on two union members clash too: the
    // planner-added copy gets an alias
    #[test]
    fn list_depths_apart_get_an_alias() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { u: U }
union U @join__type(graph: A) @join__unionMember(graph: A, member: "A") @join__unionMember(graph: A, member: "B") = A | B
type A @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  tags: [String] @join__field(graph: A) @join__field(graph: B, external: true)
  extraA: String @join__field(graph: B, requires: "tags")
}
type B @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  tags: [[String]] @join__field(graph: A) @join__field(graph: B, external: true)
  extraB: String @join__field(graph: B, requires: "tags")
}
"#;
        let texts = request_texts(SDL, "{ u { ... on A { extraA } ... on B { extraB } } }");
        let root = texts.iter().find(|t| t.contains("{u{")).unwrap();
        assert!(root.contains(":tags"), "{texts:#?}");
    }

    const NODES: &str = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { node: Node state: State }
interface Node @join__type(graph: A) { id: ID! }
type InternalNode implements Node @join__type(graph: A) @join__implements(graph: A, interface: "Node") @inaccessible { id: ID! }
type User implements Node @join__type(graph: A) @join__implements(graph: A, interface: "Node") { id: ID! name: String }
type Doc implements Node @join__type(graph: A) @join__implements(graph: A, interface: "Node") { id: ID! }
enum State @join__type(graph: A) { ACTIVE OFF }
"#;

    // an @inaccessible type is never written, also when it's the only one possible
    #[test]
    fn a_lone_inaccessible_type_is_null() {
        let sdl = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { node: Node }
interface Node @join__type(graph: A) { id: ID! }
type InternalNode implements Node @join__type(graph: A) @join__implements(graph: A, interface: "Node") @inaccessible { id: ID! }
"#;
        let body = respond(
            sdl,
            "{ node { __typename id } }",
            r#"{"data":{"node":{"__typename":"InternalNode","id":"7"}}}"#,
        );
        assert!(!body.contains("InternalNode"), "{body}");
        assert!(body.contains(r#""node":null"#), "{body}");
    }

    // with one possible type, a `__typename` naming another one is null, not that type
    #[test]
    fn a_lone_type_with_another_name_is_null() {
        let sdl = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { node: Node }
interface Node @join__type(graph: A) { id: ID! }
type User implements Node @join__type(graph: A) @join__implements(graph: A, interface: "Node") { id: ID! }
"#;
        let ghost = respond(
            sdl,
            "{ node { __typename id } }",
            r#"{"data":{"node":{"__typename":"Ghost","id":"7"}}}"#,
        );
        assert!(ghost.contains(r#""node":null"#), "{ghost}");
        let user = respond(
            sdl,
            "{ node { __typename id } }",
            r#"{"data":{"node":{"__typename":"User","id":"7"}}}"#,
        );
        assert!(user.contains(r#""__typename":"User""#), "{user}");
    }

    // a top-level key written with escapes is the key it says: its errors aren't lost
    #[test]
    fn escaped_top_level_errors_key() {
        let planner = PlannerSchemas::new(NODES).unwrap();
        let program = planner
            .program(
                &input(&parse("{ state }"), &[], false),
                None,
                |_| usize::MAX,
                None,
            )
            .unwrap();
        let mut run =
            crate::executor::execution::plan::OperationRun::new(&program, planner.schema(), b"{}");
        let mut out = Vec::new();
        run.prepare_ready_requests(&mut out);
        let body = r#"{"data":{"state":null},"err\u006frs":[{"message":"x"}]}"#;
        let done = run.complete(out[0].ticket, bytes::Bytes::from_static(body.as_bytes()));
        let crate::executor::execution::plan::Completion::Done {
            errors: Some((a, b)),
            ..
        } = done
        else {
            panic!("no errors read");
        };
        assert_eq!(&body[a as usize..b as usize], r#"[{"message":"x"}]"#);
    }

    // enum values and type names written with escapes read like plain ones
    #[test]
    fn escaped_enum_values_and_type_names() {
        let plain = respond(
            NODES,
            "{ node { ... on User { name } } }",
            r#"{"data":{"node":{"__typename":"User","name":"Ada"}}}"#,
        );
        assert!(plain.contains(r#""name":"Ada""#), "{plain}");
        let body = respond(
            NODES,
            "{ state node { ... on User { name } } }",
            r#"{"data":{"state":"ACT\u0049VE","node":{"__typename":"Us\u0065r","name":"Ada"}}}"#,
        );
        assert!(body.contains(r#""name":"Ada""#), "{body}");
        assert!(!body.contains(r#""state":null"#), "{body}");
        assert!(!body.contains("errors"), "{body}");
    }

    // a list depth past what a field's flags hold refuses the schema instead of losing shape
    #[test]
    fn lists_nested_past_15_are_refused() {
        let sdl = |depth: usize| {
            format!(
                r#"
schema {{ query: Query }}
enum join__Graph {{ A @join__graph(name: "a", url: "") }}
type Query @join__type(graph: A) {{ grid: {}Int!{} }}
"#,
                "[".repeat(depth),
                "]".repeat(depth)
            )
        };
        assert!(PlannerSchemas::new(&sdl(15)).is_ok());
        let err = PlannerSchemas::new(&sdl(16)).err().expect("refused");
        assert!(
            err.to_string().contains("nested more than 15 deep"),
            "{err}"
        );
    }

    // planning gives up at the deadline instead of finishing a plan nobody waits for
    #[test]
    fn planning_past_the_deadline_stops() {
        let planner =
            PlannerSchemas::new(include_str!("../../../../../bench/supergraph.graphql")).unwrap();
        let mut q = String::from("{ topProducts {");
        for i in 0..4000 {
            q.push_str(&format!(" p{i}: upc"));
        }
        q.push_str(" } }");
        let parsed = parse(&q);
        let past = Some(std::time::Instant::now());
        let err = planner
            .program(&input(&parsed, &[], false), None, |_| usize::MAX, past)
            .err()
            .expect("timed out");
        assert!(
            matches!(&err, super::ProgramError::Unplannable(why) if why == "query planning timed out"),
            "{err:?}"
        );
        let later = Some(std::time::Instant::now() + std::time::Duration::from_secs(60));
        assert!(planner
            .program(&input(&parsed, &[], false), None, |_| usize::MAX, later)
            .is_ok());
    }

    // a @fromContext request with copies per value still carries the forwarded name
    #[test]
    fn forwarded_name_goes_on_requests_with_copies() {
        use crate::executor::execution::operation_name::OperationNameForwardConfig;
        use crate::executor::execution::plan::{OperationRun, PreparedRequest};
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { ps: [P] @join__field(graph: A) }
type P @join__type(graph: A, key: "id") @context(name: "c") {
  id: ID!
  currency: String @join__field(graph: A)
  items: [I] @join__field(graph: A)
}
type I @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  price: String @join__field(graph: B, contextArguments: [{context: "c", name: "cur", type: "String", selection: "{ currency }"}])
}
"#;
        let planner = PlannerSchemas::new(SDL).unwrap();
        let query = "query Shop { ps { items { price } } }";
        let config = OperationNameForwardConfig::all();
        let program = planner
            .program(
                &input(&parse(query), &[], false),
                Some(("Shop", &config)),
                |_| usize::MAX,
                None,
            )
            .unwrap();
        let mut run = OperationRun::new(&program, planner.schema(), b"{}");
        let (mut out, mut sent) = (Vec::new(), Vec::new());
        while !run.is_done() {
            out.clear();
            run.prepare_ready_requests(&mut out);
            for PreparedRequest {
                ticket: request,
                body,
            } in out.drain(..)
            {
                let body = String::from_utf8(body).unwrap();
                let answer = if body.contains("_entities") {
                    r#"{"data":{}}"#
                } else {
                    r#"{"data":{"ps":[{"id":"1","currency":"EUR","items":[{"__typename":"I","id":"a"}]},{"id":"2","currency":"USD","items":[{"__typename":"I","id":"b"}]}]}}"#
                };
                sent.push(body);
                run.complete(request, bytes::Bytes::from(answer));
            }
        }
        let entities: Vec<&String> = sent.iter().filter(|b| b.contains("_entities")).collect();
        assert_eq!(entities.len(), 1, "{entities:#?}");
        assert!(entities[0].contains("query Shop__3("), "{}", entities[0]);
        assert!(
            entities[0].contains(r#""operationName":"Shop__3""#),
            "{}",
            entities[0]
        );
    }

    #[test]
    fn plans_the_wfg_operations() {
        plans_operations(
            "fixture/wfg/supergraph.graphql",
            &[
                "fixture/wfg/query-1.graphql",
                "fixture/wfg/query-2.graphql",
                "fixture/wfg/mutation-1.graphql",
            ],
        );
    }

    #[test]
    fn plans_the_bfg_operations() {
        plans_operations(
            "fixture/bfg/supergraph.graphql",
            &[
                "fixture/bfg/operation-2.graphql",
                "fixture/bfg/operation-1.graphql",
            ],
        );
    }

    #[test]
    fn plans_the_bench_operation() {
        plans_operations(
            "../../bench/supergraph.graphql",
            &["../../bench/operation.graphql"],
        );
    }

    /// A mutation field waits for the entity call under the one before it, and shares a
    /// request with it only when that one is done there.
    #[test]
    fn mutation_plan() {
        let path = "fixture/tests/mutation-stops-on-null.supergraph.graphql";
        let sdl = std::fs::read_to_string(path).unwrap();
        let planner = PlannerSchemas::new(&sdl).unwrap();
        let state = read_supergraph_state(path);
        let plan = |query| {
            planner
                .plan(query, &state, 0)
                .unwrap()
                .into_executable()
                .to_string()
        };
        insta::assert_snapshot!(plan(
            r#"mutation { create(name: "x") { id isExpensive } double: multiply(by: 2) }"#
        ));
        insta::assert_snapshot!(plan(
            r#"mutation { create(name: "x") { id name } double: multiply(by: 2) }"#
        ));
    }

    /// A fetch whose fields are all under `@include`/`@skip` runs only when one of them is on,
    /// a batch alias the same.
    #[test]
    fn run_if_plan() {
        let path = "../../bench/supergraph.graphql";
        let sdl = std::fs::read_to_string(path).unwrap();
        let planner = PlannerSchemas::new(&sdl).unwrap();
        let state = read_supergraph_state(path);
        let plan = planner
            .plan(
                "query($skip: Boolean!, $include: Boolean!) { me { name reviews { product { upc ... on Product @skip(if: $skip) @include(if: $include) { name } } } } }",
                &state,
                 0,
            )
            .unwrap();
        insta::assert_snapshot!(plan.into_executable().to_string());
    }

    #[test]
    fn products_plan() {
        let path = "../../bench/supergraph.graphql";
        let sdl = std::fs::read_to_string(path).unwrap();
        let planner = PlannerSchemas::new(&sdl).unwrap();
        let state = read_supergraph_state(path);
        let plan = planner
            .plan(
                "query($n: Int) { topProducts(first: $n) { upc name reviews { body author { name } } } }",
                &state,
                 0,
            )
            .unwrap();
        insta::assert_snapshot!(plan.into_executable().to_string());
    }

    /// A literal `if:` is planned like the router runs it: an always-off selection isn't
    /// fetched, an always-on one is fetched without conditions. A fetch whose conditions can't
    /// all hold is left out.
    #[test]
    fn literal_if_plan() {
        let path = "../../bench/supergraph.graphql";
        let sdl = std::fs::read_to_string(path).unwrap();
        let planner = PlannerSchemas::new(&sdl).unwrap();
        let state = read_supergraph_state(path);
        let plan = |query| {
            planner
                .plan(query, &state, 0)
                .unwrap()
                .into_executable()
                .to_string()
        };
        insta::assert_snapshot!(plan(
            "{ me { name @include(if: true) id @skip(if: true) reviews @skip(if: false) { body } } }"
        ));
        insta::assert_snapshot!(plan(
            "query($x: Boolean!) { me { name ... @include(if: $x) { reviews @skip(if: $x) { product { name } } } } }"
        ));
    }

    /// A plan with `@defer` lists each deferred part with what it delivers and its fetches
    #[test]
    fn exposed_defer_plan() {
        let path = "../../bench/supergraph.graphql";
        let sdl = std::fs::read_to_string(path).unwrap();
        let planner = PlannerSchemas::new(&sdl).unwrap();
        let show = |query| {
            let plan = planner
                .exposed_plan(&input(&parse(query), &[], true), &|_| usize::MAX, None)
                .unwrap();
            sonic_rs::to_string_pretty(&plan).unwrap()
        };
        insta::assert_snapshot!(show(
            r#"{ topProducts { upc ... @defer(label: "reviews") { reviews { body } } } }"#
        ));
        insta::assert_snapshot!(show(
            r#"{ topProducts { upc ... @defer(label: "reviews") { reviews { body author { id ... @defer(label: "author") { name } } } } } }"#
        ));
    }

    // a fragment or field whose whole selection is deferred isn't in a part's text at all
    #[test]
    fn defer_display_drops_emptied_selections() {
        let sdl = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { user: User }
type User @join__type(graph: A, key: "id") { id: ID! name: String friend: User }
"#;
        let planner = PlannerSchemas::new(sdl).unwrap();
        let display = |query| {
            planner
                .with_requests(
                    &input(&parse(query), &[], true),
                    &|_| usize::MAX,
                    None,
                    super::unfetchable,
                    |_, p, _| Ok(super::exposed::defer_layout(p).display),
                )
                .unwrap()
        };
        let d = display("{ ... on Query { ... @defer { user { id } } } user { id } }");
        assert_eq!(d.primary.as_deref(), Some("{ user { id } }"));
        let d = display("{ user { ... @defer { name } } user { id } }");
        assert_eq!(d.primary.as_deref(), Some("{ user { id } }"));
        let d = display("{ user { id ... @defer { friend { ... @defer { name } } } } }");
        assert_eq!(d.parts[0], None);
    }

    /// How a subscription, a `@fromContext` argument and an interface object show in an
    /// exposed plan
    #[test]
    fn exposed_plan_shapes() {
        let show = |path: &str, query: &str| {
            let sdl = std::fs::read_to_string(path).unwrap();
            let planner = PlannerSchemas::new(&sdl).unwrap();
            let state = read_supergraph_state(path);
            let plan = planner.plan(query, &state, 0).unwrap();
            sonic_rs::to_string_pretty(&plan).unwrap()
        };
        insta::assert_snapshot!(show(
            "../../e2e/supergraph.graphql",
            "subscription { reviewAdded { body product { name } } }",
        ));
        insta::assert_snapshot!(show(
            "fixture/tests/context-basic.supergraph.graphql",
            "{ account { txs { fromInterface } } }",
        ));
        insta::assert_snapshot!(show(
            "fixture/tests/simple-interface-object.supergraph.graphql",
            "{ users { id username } }",
        ));
    }

    /// `extensions.queryPlan` for each kind of fetch: variables, a subscription, a mutation, a
    /// `@fromContext` argument
    #[test]
    fn exposed_fetch_kinds() {
        let show = |path: &str, query: &str| {
            let sdl = std::fs::read_to_string(path).unwrap();
            let planner = PlannerSchemas::new(&sdl).unwrap();
            let plan = planner
                .exposed_plan(&input(&parse(query), &[], true), &|_| usize::MAX, None)
                .unwrap();
            sonic_rs::to_string_pretty(&plan).unwrap()
        };
        insta::assert_snapshot!(show(
            "../../bench/supergraph.graphql",
            "query ($first: Int = 2) { topProducts(first: $first) { upc inStock } }",
        ));
        insta::assert_snapshot!(show(
            "../../e2e/supergraph.graphql",
            "subscription { reviewAdded { body product { name } } }",
        ));
        insta::assert_snapshot!(show(
            "../../e2e/supergraph.graphql",
            "mutation ($file: Upload) { upload(file: $file) }",
        ));
        insta::assert_snapshot!(show(
            "fixture/tests/context-basic.supergraph.graphql",
            "{ account { txs { fromInterface } } }",
        ));
    }

    /// With `flat_defer` the deferred part is planned as plain fetches, the same ones the
    /// operation without `@defer` gets
    #[test]
    fn flat_defer_plan() {
        let path = "../../bench/supergraph.graphql";
        let sdl = std::fs::read_to_string(path).unwrap();
        let planner = PlannerSchemas::new(&sdl).unwrap();
        let state = read_supergraph_state(path);
        let deferred =
            "{ topProducts { upc name ... @defer { reviews { body author { name } } } } }";
        let flat = planner.plan_with(deferred, &state, 0, true).unwrap();
        let plain = planner
            .plan(
                "{ topProducts { upc name reviews { body author { name } } } }",
                &state,
                0,
            )
            .unwrap();
        let count =
            |p: super::QueryPlan<super::Planning>| p.into_executable().schedule().fetch_count();
        assert_eq!(count(flat), count(plain));
    }

    /// `run_with`, planned with entity reuse on or off
    fn run_reusing(
        sdl: &str,
        query: &str,
        reuse: bool,
        answer: impl Fn(&str) -> &'static str,
    ) -> (String, Vec<String>) {
        let planner = PlannerSchemas::new(sdl).unwrap();
        let parsed = parse(query);
        let mut planning = input(&parsed, &[], false);
        planning.reuse = reuse;
        let program = planner
            .program(&planning, None, |_| usize::MAX, None)
            .unwrap();
        let mut run =
            crate::executor::execution::plan::OperationRun::new(&program, planner.schema(), b"{}");
        let (mut out, mut sent) = (Vec::new(), Vec::new());
        while !run.is_done() {
            out.clear();
            run.prepare_ready_requests(&mut out);
            for prepared in out.drain(..) {
                let body = String::from_utf8(prepared.body).unwrap();
                let reply = answer(&body);
                sent.push(body);
                run.complete(prepared.ticket, bytes::Bytes::from_static(reply.as_bytes()));
            }
        }
        (String::from_utf8(run.finish().0).unwrap(), sent)
    }

    // the same selection under two keys is two `_entities` lists: one shared alias sends
    // only the first fetch's representations
    #[test]
    fn same_selection_under_two_keys_sends_both_representations() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
}
type Query @join__type(graph: A) @join__type(graph: B) @join__type(graph: C) {
  fromA: Product @join__field(graph: A)
  fromC: Product @join__field(graph: C)
}
type Product @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: B, key: "sku") @join__type(graph: C, key: "sku") {
  id: ID! @join__field(graph: A) @join__field(graph: B)
  sku: ID! @join__field(graph: B) @join__field(graph: C)
  price: Int @join__field(graph: B)
}
"#;
        let (_, sent) = run_reusing(SDL, "{ fromA { price } fromC { price } }", false, |body| {
            if body.contains("_entities") {
                r#"{"data":{}}"#
            } else if body.contains("fromA") {
                r#"{"data":{"fromA":{"__typename":"Product","id":"1"}}}"#
            } else {
                r#"{"data":{"fromC":{"__typename":"Product","sku":"s1"}}}"#
            }
        });
        let entities: Vec<&String> = sent.iter().filter(|b| b.contains("_entities")).collect();
        assert!(
            entities.iter().any(|b| b.contains(r#""id":"1""#)),
            "{sent:#?}"
        );
        assert!(
            entities.iter().any(|b| b.contains(r#""sku":"s1""#)),
            "{sent:#?}"
        );
    }

    // with entity reuse, a subtype fragment's fields under an interface position are there
    // for that subtype only: `... on User { name }` doesn't make a Product's `name` reusable
    #[test]
    fn reuse_skips_fields_of_a_narrower_fragment() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) @join__type(graph: B) {
  nodes: [Node] @join__field(graph: A)
  featured: Product @join__field(graph: B)
}
interface Node @join__type(graph: A) { id: ID! name: String }
type User implements Node @join__type(graph: A, key: "id") @join__implements(graph: A, interface: "Node") { id: ID! name: String }
type Product implements Node @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__implements(graph: A, interface: "Node") {
  id: ID!
  name: String @join__field(graph: A)
  title: String @join__field(graph: A)
}
"#;
        for query in [
            "{ nodes { __typename id ...U ...P } featured { id name } } fragment U on User { name } fragment P on Product { name: title }",
            "{ nodes { __typename id ... on User { name } ... on Product { name: title } } featured { id name } }",
        ] {
            let (response, _) = run_reusing(SDL, query, true, |body| {
                if body.contains("_entities") {
                    r#"{"data":{"_entities":[{"name":"THE NAME"}]}}"#
                } else if body.contains("nodes") {
                    r#"{"data":{"nodes":[{"__typename":"Product","id":"1","name":"THE TITLE"}]}}"#
                } else {
                    r#"{"data":{"featured":{"__typename":"Product","id":"1"}}}"#
                }
            });
            assert!(
                response.contains(r#""featured":{"id":"1","name":"THE NAME"}"#),
                "{query}: {response}"
            );
        }
    }

    // a field under an interface position that its object type only has through `@provides`
    // isn't the subgraph's own: an entity elsewhere still asks the owner for it
    #[test]
    fn reuse_skips_a_provided_field_under_an_interface() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) @join__type(graph: B) {
  featuredNode: Node @join__field(graph: A, provides: "... on User { name }")
  user: User @join__field(graph: A)
}
interface Node @join__type(graph: A) { id: ID! name: String }
type User implements Node @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__implements(graph: A, interface: "Node") {
  id: ID!
  name: String @join__field(graph: A, external: true) @join__field(graph: B)
}
"#;
        let query = "{ featuredNode { id name } user { id name } }";
        let (response, sent) = run_reusing(SDL, query, true, |body| {
            if body.contains("_entities") {
                r#"{"data":{"_entities":[{"name":"FROM B"}]}}"#
            } else {
                r#"{"data":{"featuredNode":{"__typename":"User","id":"1","name":"PROVIDED"},"user":{"__typename":"User","id":"1"}}}"#
            }
        });
        assert!(
            response.contains(r#""user":{"id":"1","name":"FROM B"}"#),
            "{response}\n{sent:#?}"
        );
    }

    // `@requires` arguments that differ only inside a string, or between list items, are
    // different prices: each gets its own alias and its own value
    #[test]
    fn requires_arguments_differ_inside_strings_and_lists() {
        for (usd, eur) in [(r#"\"USD\""#, r#"\"US D\""#), ("[1,2]", "[12]")] {
            let sdl = format!(
                r#"
schema {{ query: Query }}
enum join__Graph {{
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}}
type Query @join__type(graph: A) {{ orders: [Order] @join__field(graph: A) }}
type Order @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {{
  id: ID!
  price(c: String, l: [Int]): Int @join__field(graph: A) @join__field(graph: B, external: true)
  usd: Int @join__field(graph: B, requires: "price({a}: {usd})")
  eur: Int @join__field(graph: B, requires: "price({a}: {eur})")
}}
"#,
                a = if usd.starts_with('[') { "l" } else { "c" },
            );
            let (_, sent) = run_with(&sdl, "{ orders { usd eur } }", |body| {
                if body.contains("_entities") {
                    r#"{"data":{"_entities":[]}}"#
                } else {
                    r#"{"data":{"orders":[]}}"#
                }
            });
            assert_eq!(sent[0].matches("price(").count(), 2, "{sent:#?}");
        }
    }

    // a deferred field with the arguments in another order is still the list the primary
    // part reads: it's read once and the bodies land by key
    #[test]
    fn deferred_list_with_reordered_arguments_goes_by_key() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { me: User @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  reviews(first: Int, offset: Int): [Review] @join__field(graph: B)
}
type Review @join__type(graph: B, key: "id") {
  id: ID!
  body: String @join__field(graph: B)
}
"#;
        let planner = PlannerSchemas::new(SDL).unwrap();
        for query in [
            "{ me { id reviews(first: 2, offset: 0) { id } ... @defer { reviews(offset: 0 first: 2) { body } } } }",
            "{ me { id ... @defer { reviews(first: 2, offset: 0) { id } } ... @defer { reviews(offset:0,first:2) { body } } } }",
        ] {
            shared_list_by_key(&planner, query);
        }
    }

    const ALIASED_KEY: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { product: Product @join__field(graph: A) }
type Product @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  sku: String @join__field(graph: A)
  title: String @join__field(graph: A)
  price: Int @join__field(graph: B)
}
"#;

    // the same field written with other spacing, commas or argument order is one field:
    // one selection in the request, not two
    #[test]
    fn same_arguments_written_differently_merge() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { f(x: Int, y: Int): T }
type T @join__type(graph: A) { a: Int b: Int }
"#;
        let one = |query| {
            let texts = request_texts(SDL, query);
            assert_eq!(texts.len(), 1, "{texts:?}");
            assert_eq!(texts[0].matches("f(").count(), 1, "{texts:?}");
        };
        one("{ f(x:1) { a } f(x: 1) { b } }");
        one("{ f(x:1,y:2) { a } f(y:2,x:1) { b } }");
        one("query($v: Boolean!) { f(x:1) @include(if:$v) { a } f(x:1) @include(if: $v) { b } }");
    }

    const ARGS_SDL: &str = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
input In { a: Int b: Int c: In }
type Query @join__type(graph: A) {
  f(tags: [String], filter: In, filters: [In]): T
  secret: Int
  public: Int
  me: Query
}
type T @join__type(graph: A) { a: Int b: Int }
"#;

    // input object fields in another order are the same value, at any depth
    #[test]
    fn object_fields_in_another_order_merge() {
        for q in [
            "{ f(filter:{a:1,b:2}) { a } f(filter:{b:2,a:1}) { b } }",
            "{ f(filter:{c:{a:1,b:2}}) { a } f(filter:{c:{b:2,a:1}}) { b } }",
            "{ f(filters:[{a:1,b:2}]) { a } f(filters:[{b:2,a:1}]) { b } }",
        ] {
            let texts = request_texts(ARGS_SDL, q);
            assert_eq!(texts.len(), 1, "{texts:?}");
            assert_eq!(texts[0].matches("f(").count(), 1, "{texts:?}");
        }
    }

    // `"" "abc" ""` is three strings, not the block string `"""abc"""`: the two `me`s don't
    // share one subtree, each `f` keeps its own argument
    #[test]
    fn adjacent_strings_stay_apart() {
        let q =
            r#"{ a: me { f(tags: ["", "abc", ""]) { a } } b: me { f(tags: ["""abc"""]) { a } } }"#;
        let texts = request_texts(ARGS_SDL, q);
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert_eq!(texts[0].matches("f(").count(), 2, "{texts:?}");
    }

    // a block string goes out plain (`""`), and a string right after it keeps its space:
    // glued, `"" ""` would read as a block string quote and swallow the list
    #[test]
    fn a_plain_printed_block_string_stays_apart_from_the_next_string() {
        let q = r#"{ me { f(tags: [""" """""" """""" """]) { a } } }"#;
        let texts = request_texts(ARGS_SDL, q);
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(texts[0].contains(r#"f(tags:["" "" ""])"#), "{texts:?}");
    }

    // a subgraph may call its root something else, so a fragment that only adds a condition
    // on a root type goes out untyped, written typed or not, at the top or under a field
    #[test]
    fn root_condition_fragments_go_out_untyped() {
        const SDL: &str = r#"
schema { query: Query mutation: Mutation }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { me: Query secret: Int public: Int }
type Mutation @join__type(graph: A) { a: Int b: Int }
"#;
        for q in [
            "query($x: Boolean!) { secret ... @include(if: $x) { public } }",
            "query($x: Boolean!) { secret ... on Query @include(if: $x) { public } }",
            "query($x: Boolean!) { me { secret ... @skip(if: $x) { public } } }",
            "query($x: Boolean!) { secret ...F @include(if: $x) } fragment F on Query { public }",
            "mutation($x: Boolean!) { a ... @include(if: $x) { b } }",
        ] {
            let texts = request_texts(SDL, q);
            assert_eq!(texts.len(), 1, "{q}: {texts:?}");
            assert!(!texts[0].contains("on "), "{q}: {texts:?}");
            assert!(texts[0].contains("... @"), "{q}: {texts:?}");
        }
    }

    // the client's own directives stay with the router: a subgraph gets only @include/@skip,
    // on fields and on fragments alike
    #[test]
    fn custom_directives_stay_out_of_subgraph_requests() {
        let q = r#"query($x: Boolean!) { secret @audit(tag: "f") @include(if: $x) ... @audit(tag: "g") { public } me { ... on Query @audit @skip(if: $x) { public } } }"#;
        let texts = request_texts(ARGS_SDL, q);
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(!texts[0].contains("audit"), "{texts:?}");
        assert!(texts[0].contains("secret @include(if:$x)"), "{texts:?}");
        assert!(texts[0].contains("@skip(if:$x)"), "{texts:?}");
    }

    // a key the planner adds deep under one union member can't take a name the client gave
    // another member's field there: both `box`es are one object in the response
    #[test]
    fn added_key_under_a_member_avoids_a_sibling_members_alias() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { result: Result @join__field(graph: A) }
union Result @join__type(graph: A) @join__unionMember(graph: A, member: "Left") @join__unionMember(graph: A, member: "Right") = Left | Right
type Left @join__type(graph: A) { box: Caption }
type Right @join__type(graph: A) { box: Product }
type Caption @join__type(graph: A) { text: String }
type Product @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  price: Int @join__field(graph: B)
}
"#;
        let q = "{ result { ... on Left { box { id: text } } ... on Right { box { price } } } }";
        let texts = request_texts(SDL, q);
        assert!(!texts[0].contains("box{__typename id}"), "{texts:?}");
        let (out, sent) = run_with(SDL, q, |body| {
            if body.contains("_entities") {
                assert!(body.contains(r#""id":"p1""#), "{body}");
                r#"{"data":{"_entities":[{"price":5}]}}"#
            } else {
                Box::leak(
                    body.split("Right{box{")
                        .nth(1)
                        .and_then(|rest| rest.split(':').next()?.split(' ').next_back())
                        .map(|alias| {
                            format!(r#"{{"data":{{"result":{{"__typename":"Right","box":{{"__typename":"Product","{alias}":"p1"}}}}}}}}"#)
                        })
                        .unwrap_or_else(|| panic!("{body}"))
                        .into_boxed_str(),
                )
            }
        });
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert!(out.contains(r#""box":{"price":5}"#), "{out}");
    }

    // with two fragments of one name (only when a plugin drops validation errors) the last one
    // wins, like everywhere else
    #[test]
    fn duplicate_fragment_last_one_wins() {
        let q = "{ ...F } fragment F on Query { secret } fragment F on Query { public }";
        let texts = request_texts(ARGS_SDL, q);
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(
            texts[0].contains("public") && !texts[0].contains("secret"),
            "{texts:?}"
        );
        // the first `F` spreads itself, but it's never the one used
        let q = "{ ...F } fragment F on Query { ...F } fragment F on Query { public }";
        let texts = request_texts(ARGS_SDL, q);
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(texts[0].contains("public"), "{texts:?}");
    }

    #[test]
    fn spread_identity_keeps_the_name_across_trivia() {
        for gap in ["# note\n", "\u{feff}", "@audit(x:1)"] {
            let query = format!("query($c:Boolean!) {{ left:me {{ ...A {gap} @include(if:$c) }} right:me {{ ...B {gap} @include(if:$c) }} }} fragment A on User {{ value:name }} fragment B on User {{ value:bio }}");
            let text = request_texts(ME_AND_BIO, &query).join(" ");
            assert!(
                text.contains("value:name") && text.contains("value:bio"),
                "{text}"
            );
        }
    }

    #[test]
    fn field_identity_keeps_arguments_and_guards_around_router_directives() {
        let sdl = ME_AND_NAME.replace(
            "id: ID!",
            "id: ID! label(n:Int): String @join__field(graph: A)",
        );
        let q = "query($a:Boolean!,$b:Boolean!) { me {
            x:label(n:1) @include(if:$a) @audit @skip(if:$b)
            x:label(n:1) @include(if:$a) @skip(if:$b)
            y:label(n:2) @audit @include(if:$b)
            z:label(n:1) # keep
            @include(if:$a)
            label(n:1) @include(if:true) @audit @skip(if:false)
            label(n:1)
        } }";
        let planner = PlannerSchemas::new(&sdl).unwrap();
        let op = super::op::parse(q, planner.schema()).unwrap();
        let ids: Vec<_> = op.fields.iter().map(|f| f.field_signature).collect();
        assert_eq!(ids[0], ids[1]);
        assert_ne!(ids[1], ids[2]);
        assert_ne!(ids[2], ids[3]);
        assert_eq!(ids[4], ids[5]);
    }

    #[test]
    fn provided_fields_keep_the_deferred_spread_guard() {
        let sdl = ME_AND_NAME
            .replace(
                "me: User @join__field(graph: A)",
                "me: User @join__field(graph: A, provides: \"name\")",
            )
            .replace(
                "name: String @join__field(graph: B)",
                "name: String @join__field(graph: B) @join__field(graph: A, external: true)",
            );
        let text = request_texts(&sdl, "query($c:Boolean!){ me { id ... @defer { ...F @skip(if:$c) } } } fragment F on User { name }");
        assert_eq!(text.len(), 1);
        assert!(
            text[0].contains("@skip(if:$c)") && text[0].contains("name"),
            "{text:?}"
        );
    }

    #[test]
    fn deferred_local_keys_keep_fragment_guards() {
        for fragment in [
            "... @include(if:$c) @defer { late:id }",
            "...F @include(if:$c) @defer",
        ] {
            let query = format!(
                "query($c:Boolean!) {{ me {{ id {fragment} }} }} fragment F on User {{ late:id }}"
            );
            let text = request_texts(ME_AND_NAME, &query);
            assert_eq!(text.len(), 1);
            assert!(
                text[0].contains("@include(if:$c)") && text[0].contains("late:id"),
                "{text:?}"
            );
            let (body, sent) = run_deferred(
                ME_AND_NAME,
                &query,
                br#"{"c":false}"#,
                |_| r#"{"data":{"me":{"id":"1"}}}"#,
            );
            assert_eq!(sent.len(), 1);
            assert!(!body.contains("late"), "{body}");
            assert!(
                sent[0].contains("@include") && sent[0].contains("\"c\":false"),
                "{sent:?}"
            );
        }
    }

    #[test]
    fn deferred_guard_reuses_an_unconditional_key() {
        let query =
            "query($c:Boolean!){ me { id ... @include(if:$c) @defer { id late:id name } } }";
        let texts = request_texts(ME_AND_NAME, query);
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert_eq!(texts[0].matches("id").count(), 2, "{texts:?}");
    }

    /// The request texts the planner prints for `query`, deferred blocks too
    fn request_texts(sdl: &str, query: &str) -> Vec<String> {
        let planner = PlannerSchemas::new(sdl).unwrap();
        let op = super::op::parse(query, planner.schema()).unwrap();
        let p = super::plan::plan(planner.schema(), &op);
        super::print::requests(&p)
            .into_iter()
            .map(|r| r.text)
            .collect()
    }

    // a block string with a blank line shorter than the indent is the same value as the plain
    // one: the two aliases may share a selection, but it prints that value, not `"x\n \ny"`
    #[test]
    fn a_short_blank_line_in_a_block_string_goes_out_empty() {
        let shapes = include_str!("../../../fixture/tests/diff-shapes.supergraph.graphql");
        let q = "query($v: Int) {\n  a: me { count(filter: { a: $v, s: \"\"\"\n  x\n \n  y\n\"\"\" }) }\n  b: me { count(filter: { a: $v, s: \"x\\n\\ny\" }) }\n}";
        let texts = request_texts(shapes, q);
        assert!(texts.iter().all(|t| !t.contains(r#"x\n \ny"#)), "{texts:?}");
        assert!(
            texts.iter().any(|t| t.contains(r#"s:"x\n\ny""#)),
            "{texts:?}"
        );
    }

    const SHARED_LIST: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
input Filter { a: Int b: Int c: Inner }
input Inner { x: Int y: Int }
type Query @join__type(graph: A) {
  me: User @join__field(graph: A)
  topProducts(first: Int): [Product] @join__field(graph: A)
  products(min: Float): [Product] @join__field(graph: A)
}
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  reviews(filter: Filter): [Review] @join__field(graph: B)
}
type Review @join__type(graph: B, key: "id") {
  id: ID!
  body: String @join__field(graph: B)
}
type Product @join__type(graph: A, key: "upc") @join__type(graph: B, key: "upc") {
  upc: ID!
  name: String @join__field(graph: B)
}
"#;

    /// How many requests read `field`, and does one fetch Reviews by key
    fn list_reads(query: &str, field: &str) -> (usize, bool) {
        let texts = request_texts(SHARED_LIST, query);
        let reads = texts.iter().filter(|t| t.contains(field)).count();
        (reads, texts.iter().any(|t| t.contains("...on Review")))
    }

    // `@defer(if: $d)` on the reader doesn't make it read the list again: only the owner has
    // to be unconditional, the bodies still come by the reviews' key
    #[test]
    fn conditional_defer_reads_a_shared_list_once() {
        let q = "query Q($d: Boolean!) { me { id reviews { id } ... @defer(if: $d) { reviews { body } } } }";
        assert_eq!(
            list_reads(q, "reviews"),
            (1, true),
            "{:#?}",
            request_texts(SHARED_LIST, q)
        );
        let q = "query Q($d: Boolean!, $i: Boolean!) { me { id reviews { id } ... @include(if: $i) @defer { reviews { body } } } }";
        assert_eq!(
            list_reads(q, "reviews"),
            (1, true),
            "{:#?}",
            request_texts(SHARED_LIST, q)
        );
    }

    // a space in a root field's arguments is still the primary part's field: the list is read
    // once and the deferred names come by key
    #[test]
    fn deferred_root_field_with_other_spacing_reads_once() {
        let q = "query Q($n: Int!) { topProducts(first:$n) { upc } ... @defer { topProducts(first: $n) { name } } }";
        let texts = request_texts(SHARED_LIST, q);
        let reads: usize = texts.iter().map(|t| t.matches("topProducts").count()).sum();
        assert_eq!(reads, 1, "{texts:#?}");
    }

    // equal floats spelled two ways are the same argument: the list is read once
    #[test]
    fn deferred_root_field_with_equal_floats_reads_once() {
        let q = "{ products(min: 1.0) { upc } ... @defer { products(min: 1.00) { name } } }";
        let texts = request_texts(SHARED_LIST, q);
        let reads: usize = texts.iter().map(|t| t.matches("products").count()).sum();
        assert_eq!(reads, 1, "{texts:#?}");
        // an int isn't a float
        let q = "{ products(min: 1) { upc } ... @defer { products(min: 1.0) { name } } }";
        let texts = request_texts(SHARED_LIST, q);
        let reads: usize = texts.iter().map(|t| t.matches("products").count()).sum();
        assert_eq!(reads, 2, "{texts:#?}");
    }

    // input object fields in another order, at any depth, are the same argument
    #[test]
    fn deferred_list_with_reordered_object_fields_reads_once() {
        for q in [
            "query Q($n: Int!) { me { id reviews(filter: {a: $n, b: 2}) { id } ... @defer { reviews(filter: {b: 2, a: $n}) { body } } } }",
            "query Q($n: Int!) { me { id reviews(filter: {a: $n, c: {x: 1, y: $n}}) { id } ... @defer { reviews(filter: {c: {y: $n, x: 1}, a: $n}) { body } } } }",
        ] {
            assert_eq!(list_reads(q, "reviews"), (1, true), "{:#?}", request_texts(SHARED_LIST, q));
        }
    }

    // the alias of a field a subgraph types its own way skips response keys the operation
    // writes, and the value still lands under the client's key
    #[test]
    fn typed_alias_skips_written_keys() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { search: [Search] @join__field(graph: A) }
union Search @join__type(graph: A) @join__unionMember(graph: A, member: "Book") @join__unionMember(graph: A, member: "Film") = Book | Film
type Book @join__type(graph: A) {
  title: String @join__field(graph: A, type: "String!")
  subtitle: String
}
type Film @join__type(graph: A) { title: String }
"#;
        let (response, sent) = run_with(
            SDL,
            "{ search { ... on Book { title title__Book: subtitle } } }",
            |_| r#"{"data":{"search":[{"__typename":"Book","title__Book_2":"T","title__Book":"S"}]}}"#,
        );
        assert_eq!(sent[0].matches("title__Book:").count(), 1, "{sent:#?}");
        assert!(sent[0].contains("title__Book_2:title"), "{sent:#?}");
        assert!(
            response.contains(r#""title":"T","title__Book":"S""#),
            "{response}"
        );
    }

    // a schema field named like the typed alias, selected by the planner as the entity key,
    // keeps its name: the alias moves on
    #[test]
    fn typed_alias_skips_schema_names() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { search: [Search] @join__field(graph: A) }
union Search @join__type(graph: A) @join__unionMember(graph: A, member: "Book") @join__unionMember(graph: A, member: "Film") = Book | Film
type Book @join__type(graph: A, key: "title__Book") @join__type(graph: B, key: "title__Book") {
  title__Book: ID!
  title: String @join__field(graph: A, type: "String!")
  price: Int @join__field(graph: B)
}
type Film @join__type(graph: A) { title: String }
"#;
        let texts = request_texts(SDL, "{ search { ... on Book { title price } } }");
        assert!(texts[0].contains("title__Book_2:title"), "{texts:#?}");
        assert_eq!(texts[0].matches("title__Book:").count(), 0, "{texts:#?}");
    }

    // two `@provides` variants of one fragment in one request are two fragment definitions
    // with two names
    #[test]
    fn provides_variants_of_a_fragment_get_their_own_names() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) {
  featured: Product @join__field(graph: A, provides: "name")
  regular: Product @join__field(graph: A)
}
type Product @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  name: String @join__field(graph: A, external: true) @join__field(graph: B)
}
"#;
        let q = "{ a: featured { x: id ...F } b: featured { y: id ...F } c: regular { z: id ...F } d: regular { w: id ...F } } fragment F on Product { id name }";
        let texts = request_texts(SDL, q);
        let root = texts.iter().find(|t| t.contains("featured")).unwrap();
        let mut names: Vec<&str> = root
            .split(" fragment ")
            .skip(1)
            .map(|d| d.split(' ').next().unwrap())
            .collect();
        let all = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), all, "{root}");
        // every spread has its definition
        for spread in root.split("...").skip(1) {
            let name: String = spread
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if name != "on" {
                assert!(names.contains(&name.as_str()), "{name}: {root}");
            }
        }
    }

    // the guard of a repeated mutation field flips by its name, however the directive is
    // spelled: spaces and comments after `@` too
    #[test]
    fn repeated_mutation_guard_flips_with_spaces_after_at() {
        const SDL: &str = r#"
schema { query: Query mutation: Mutation }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { ping: Int }
type Mutation @join__type(graph: A) { create: Int count: Int }
"#;
        for query in [
            "mutation M($b: Boolean!) { create @ include(if: $b) count create }",
            "mutation M($b: Boolean!) { create @#\u{1F600}\n include(if: $b) count create }",
            "mutation M($b: Boolean!) { create @ skip(if: $b) count create }",
        ] {
            let text = request_texts(SDL, query).concat();
            let flipped = if query.contains("include") {
                "@skip(if:$b)"
            } else {
                "@include(if:$b)"
            };
            assert!(text.contains(flipped), "{query}\n{text}");
        }
    }

    // a written key that looks like our generated alias doesn't get a second field under it
    #[test]
    fn generated_alias_skips_written_keys() {
        let (_, sent) = run_with(
            ALIASED_KEY,
            "{ product { id: sku id_811c9dc5: title price } }",
            |_| r#"{"data":{"product":null}}"#,
        );
        assert_eq!(sent[0].matches("id_811c9dc5:").count(), 1, "{sent:#?}");
    }

    // a field named like our generated alias, part of a compound key, doesn't share its
    // response key with the aliased `id` next to it
    #[test]
    fn generated_alias_skips_schema_field_names() {
        let sdl = ALIASED_KEY
            .replace(
                "key: \"id\") @join__type(graph: B, key: \"id\")",
                "key: \"id\") @join__type(graph: B, key: \"id id_811c9dc5\")",
            )
            .replace("  sku: String", "  id_811c9dc5: String\n  sku: String");
        let text = request_texts(&sdl, "{ product { id: sku price } }").concat();
        assert_eq!(text.matches("id_811c9dc5").count(), 1, "{text}");
        assert!(text.contains(":id "), "{text}");
    }

    // two paths under one context each read their own field of it: neither asks for the other's
    #[test]
    fn context_inputs_stay_with_their_reader() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { shop(id: Int): Shop @join__field(graph: A) }
type Shop @join__type(graph: A, key: "id") @context(name: "c") {
  id: ID!
  currency: String @join__field(graph: A)
  locale: String @join__field(graph: A)
  item: Item @join__field(graph: A)
}
type Item @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  price: Int @join__field(graph: B, contextArguments: [{context: "c", name: "cur", type: "String", selection: "{ currency }"}])
  caption: String @join__field(graph: B, contextArguments: [{context: "c", name: "loc", type: "String", selection: "{ locale }"}])
}
"#;
        let text = request_texts(
            SDL,
            "{ a:shop(id:1){item{price}} b:shop(id:2){item{caption}} }",
        );
        let first = &text[0];
        assert_eq!(first.matches("currency").count(), 1, "{text:#?}");
        assert_eq!(first.matches("locale").count(), 1, "{text:#?}");
        let a = first.find("a:shop").unwrap();
        let b = first.find("b:shop").unwrap();
        assert!(
            first[a..b].contains("currency") && first[b..].contains("locale"),
            "{text:#?}"
        );
    }

    // `id: id` is just `id`: the planner's own key merges with it
    #[test]
    fn identity_alias_on_the_key_plans() {
        let (response, _) = run_with(ALIASED_KEY, "{ product { id: id price } }", |body| {
            if body.contains("_entities") {
                r#"{"data":{"_entities":[{"price":5}]}}"#
            } else {
                r#"{"data":{"product":{"__typename":"Product","id":"1"}}}"#
            }
        });
        assert!(
            response.contains(r#""product":{"id":"1","price":5}"#),
            "{response}"
        );
    }

    // every requirement that clashes with all before it gets its own fetch, past 32 of them too
    #[test]
    fn many_clashing_requirements_plan() {
        let fields: String = (1..=34)
            .map(|i| format!("  p{i}: Int @join__field(graph: B, requires: \"price(n: {i})\")\n"))
            .collect();
        let sdl = format!(
            r#"
schema {{ query: Query }}
enum join__Graph {{
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}}
type Query @join__type(graph: A) {{ orders: [Order] @join__field(graph: A) }}
type Order @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {{
  id: ID!
  price(n: Int!): Int @join__field(graph: A) @join__field(graph: B, external: true)
{fields}}}
"#
        );
        let all: String = (1..=34).map(|i| format!(" p{i}")).collect();
        let texts = request_texts(&sdl, &format!("{{ orders {{{all} }} }}"));
        // batched into one request: each fetch is its own `_entities`
        let entities: usize = texts.iter().map(|t| t.matches("_entities(").count()).sum();
        assert_eq!(entities, 34, "{texts:#?}");
    }

    // a list the parent's own fetch selects is read once, also when everything is in one
    // subgraph: the deferred bodies come by the reviews' key
    #[test]
    fn deferred_children_of_a_local_list_read_it_once() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { me: User }
type User @join__type(graph: A, key: "id") { id: ID! reviews: [Review] }
type Review @join__type(graph: A, key: "id") { id: ID! body: String }
"#;
        for q in [
            "{ me { id reviews { id } ... @defer { reviews { body } } } }",
            "{ me { id ... @defer { reviews { id } } ... @defer { reviews { body } } } }",
        ] {
            let texts = request_texts(SDL, q);
            let reads = texts.iter().filter(|t| t.contains("reviews")).count();
            assert_eq!(reads, 1, "{q}\n{texts:#?}");
            assert!(
                texts.iter().any(|t| t.contains("...on Review")),
                "{q}\n{texts:#?}"
            );
        }
    }

    // same list read through a fragment spread, an inline fragment or a type condition under
    // an interface: the deferred children still come by key, not a second read of the list
    #[test]
    fn deferred_children_of_a_local_list_under_a_fragment_read_it_once() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { me: User node: Node }
interface Node @join__type(graph: A) { id: ID! }
type User implements Node @join__type(graph: A, key: "id") @join__implements(graph: A, interface: "Node") { id: ID! reviews: [Review] }
type Review @join__type(graph: A, key: "id") { id: ID! body: String }
"#;
        let queries = [
            "{ me { ...G ... @defer { reviews { body } } } } fragment G on User { id reviews { id } }",
            "{ me { ... on User { id reviews { id } } ... @defer { reviews { body } } } }",
            "{ node { ... on User { id reviews { id } ... @defer { reviews { body } } } } }",
        ];
        let bad: Vec<_> = queries
            .into_iter()
            .map(|q| (q, request_texts(SDL, q)))
            .filter(|(_, t)| reads(t, "reviews") != 1 || reads(t, "...on Review") == 0)
            .collect();
        assert!(bad.is_empty(), "{bad:#?}");
    }

    const DEFER_LISTS: &str = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { me: User pet: Pet products: [Product] }
type User @join__type(graph: A, key: "id") { id: ID! name: String profile: Profile reviews: [Review] feed: [Entry] }
type Profile @join__type(graph: A, key: "id") { id: ID! reviews: [Review] }
type Review @join__type(graph: A, key: "id") { id: ID! body: String }
type Product @join__type(graph: A, key: "id") { id: ID! name: String }
interface Entry @join__type(graph: A) { id: ID! text: String }
type Post implements Entry @join__type(graph: A, key: "id") @join__implements(graph: A, interface: "Entry") { id: ID! text: String }
type Comment implements Entry @join__type(graph: A, key: "id") @join__implements(graph: A, interface: "Entry") { id: ID! text: String }
interface Node @join__type(graph: A, key: "id") { id: ID! reviews: [Review] }
interface Pet implements Node @join__type(graph: A, key: "id") @join__implements(graph: A, interface: "Node") { id: ID! reviews: [Review] }
type Dog implements Pet & Node @join__type(graph: A, key: "id") @join__implements(graph: A, interface: "Pet") @join__implements(graph: A, interface: "Node") { id: ID! reviews: [Review] }
"#;

    /// How many requests read `field` for `query` on `DEFER_LISTS`, and the texts
    fn defer_list_reads(query: &str, field: &str) -> (usize, Vec<String>) {
        let texts = request_texts(DEFER_LISTS, query);
        (reads(&texts, field), texts)
    }

    // a list under a type condition on an interface `Pet` implements: still the list the
    // deferred children go below by key
    #[test]
    fn deferred_list_under_a_super_interface_condition_reads_once() {
        let q = "{ pet { ... on Node { id reviews { id } } ... @defer { reviews { body } } } }";
        let (n, texts) = defer_list_reads(q, "reviews");
        assert!(n == 1 && reads(&texts, "...on Review") == 1, "{texts:#?}");
    }

    // a list of interface values is one list too: the deferred children don't read it again
    #[test]
    fn deferred_children_of_an_interface_list_read_it_once() {
        let q = "{ me { id feed { id } ... @defer { feed { text } } } }";
        let (n, texts) = defer_list_reads(q, "feed");
        assert_eq!(n, 1, "{texts:#?}");
    }

    // `@include(if: true)` and `@skip(if: false)` are always on: the list is still the one the
    // deferred names go below
    #[test]
    fn always_on_condition_keeps_a_shared_list() {
        for q in [
            "{ products @include(if: true) { id } ... @defer { products { name } } }",
            "{ products @skip(if: false) { id } ... @defer { products { name } } }",
        ] {
            let (n, texts) = defer_list_reads(q, "products");
            assert_eq!(n, 1, "{q}\n{texts:#?}");
        }
    }

    // the list written in a later copy of the parent field is found too
    #[test]
    fn deferred_list_in_a_later_copy_of_the_parent_reads_once() {
        let q = "{ me { id ... @defer { reviews { body } } } me { reviews { id } } }";
        let (n, texts) = defer_list_reads(q, "reviews");
        assert!(n == 1 && reads(&texts, "...on Review") == 1, "{texts:#?}");
    }

    // a deferred field written plainly after the fragment too is in the first part already
    #[test]
    fn deferred_field_written_again_after_needs_no_fetch() {
        let q = "{ me { id ... @defer { name } name } }";
        let texts = request_texts(DEFER_LISTS, q);
        assert_eq!(texts.len(), 1, "{texts:#?}");
    }

    // same with a literal `@include(if: true)` on the plain one, written before or after
    #[test]
    fn deferred_field_written_again_with_a_literal_include_needs_no_fetch() {
        for q in [
            "{ me { id ... @defer { name } name @include(if: true) } }",
            "{ me { id name @include(if: true) ... @defer { name } } }",
        ] {
            let texts = request_texts(DEFER_LISTS, q);
            assert_eq!(texts.len(), 1, "{q}\n{texts:#?}");
        }
    }

    // two fragments whose guards start the same but aren't the same: each field goes with its
    // own guards, every directive counts, not just the first
    #[test]
    fn fragments_with_the_same_first_guard_keep_their_own_guards() {
        for q in [
            "query($show: Boolean!, $hide: Boolean!) { me { id ... on User @include(if: $show) @skip(if: $hide) { bio } ... on User @include(if: $show) { name } } }",
            "query($show: Boolean!, $hide: Boolean!) { me { id ... on User @include(if: $show) { name } ... on User @include(if: $show) @skip(if: $hide) { bio } } }",
        ] {
            let (response, sent) =
                run_with_vars(ME_AND_BIO, q, br#"{"show":true,"hide":true}"#, |body| {
                    if body.contains("_entities") {
                        r#"{"data":{"_entities":[{"name":"N"}]}}"#
                    } else {
                        r#"{"data":{"me":{"__typename":"User","id":"1"}}}"#
                    }
                });
            assert!(response.contains(r#""name":"N""#), "{q}\n{response}\n{sent:#?}");
            // `bio` is skipped: it's asked for under its own `@skip`
            let entities = sent.iter().find(|b| b.contains("_entities")).unwrap();
            assert!(
                entities.contains("@skip(if:$hide){bio}"),
                "{q}\n{sent:#?}"
            );
        }
    }

    // the same written the other way round is still the same guards: one fragment
    #[test]
    fn guards_in_another_order_are_the_same_guards() {
        let q = "query($a: Boolean!, $b: Boolean!) { me { id ... on User @include(if: $a) @skip(if: $b) { bio } ... on User @skip(if: $b) @include(if: $a) { name } } }";
        let texts = request_texts(ME_AND_BIO, q);
        assert!(
            texts
                .iter()
                .any(|t| t.contains("@include(if:$a) @skip(if:$b){bio name}")),
            "{texts:#?}"
        );
    }

    // a skipped primary copy of a deferred root field doesn't have it for the deferred one: a
    // copy under other guards that only start the same isn't one the deferred field is under
    #[test]
    fn deferred_root_field_isnt_read_by_a_copy_with_more_guards() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { marker: String price: Int }
"#;
        let q = "query($show: Boolean!, $hide: Boolean!) { marker ... on Query @include(if: $show) @skip(if: $hide) { price } ... @defer { ... on Query @include(if: $show) { price } } }";
        let texts = request_texts(SDL, q);
        assert!(
            texts
                .iter()
                .any(|t| t.contains("... @include(if:$show){price}")),
            "{texts:#?}"
        );
        // the subgraph leaves the skipped copy out
        let (all, sent) = run_deferred(SDL, q, br#"{"show":true,"hide":true}"#, |body| {
            if body.contains("@include(if:$show){price}") {
                r#"{"data":{"marker":"ok","price":42}}"#
            } else {
                r#"{"data":{"marker":"ok"}}"#
            }
        });
        assert!(all.contains(r#""price":42"#), "{all}\n{sent:#?}");
    }

    // a deferred `__typename` of an interface object isn't the one its subgraph sends: the real
    // type comes from a subgraph that knows it, as without `@defer`
    #[test]
    fn deferred_typename_of_an_interface_object_asks_for_the_real_type() {
        let sdl = include_str!("../../../fixture/tests/simple-interface-object.supergraph.graphql");
        let texts = request_texts(
            sdl,
            "{ accounts { name } ... @defer { accounts { __typename } } }",
        );
        assert!(
            texts
                .iter()
                .any(|t| t.contains("_entities") && t.contains("...on Account{__typename}")),
            "{texts:#?}"
        );
    }

    // a comma or a comment between two literal conditions is still nothing but them
    #[test]
    fn literal_conditions_with_a_comma_or_comment_share_the_list() {
        for q in [
            "{ products @include(if: true), @skip(if: false) { id } ... @defer { products { name } } }",
            "{ products @include(if: true) #c\n @skip(if: false) { id } ... @defer { products { name } } }",
        ] {
            let (n, texts) = defer_list_reads(q, "products");
            assert_eq!(n, 1, "{q}\n{texts:#?}");
        }
    }

    // the deferred list's grandparent written again later: the list there is found too
    #[test]
    fn nested_deferred_list_in_a_later_copy_of_the_grandparent_reads_once() {
        let q = "{ me { profile { id ... @defer { reviews { body } } } } me { profile { reviews { id } } } }";
        let (n, texts) = defer_list_reads(q, "reviews");
        assert!(n == 1 && reads(&texts, "...on Review") == 1, "{texts:#?}");
    }

    // a field authorization took out under one alias stays out even when a skipped alias
    // before it has the same selection
    #[test]
    fn masked_field_under_a_second_alias_with_the_same_selection_stays_out() {
        let planner = PlannerSchemas::new(DEFER_LISTS).unwrap();
        let query =
            "query($show: Boolean!) { a: me @include(if: $show) { id name } b: me { id name } }";
        let doc = super::super::planner::doc::parse(query).unwrap();
        let last = query.rfind("name").unwrap();
        let rejected: Vec<u32> = (0..doc.fields.len() as u32)
            .filter(|&i| {
                let at = doc.fields[i as usize].name.as_ptr() as usize - query.as_ptr() as usize;
                at == last
            })
            .collect();
        assert_eq!(rejected.len(), 1);
        let texts = planner
            .with_requests(
                &input(&parse(query), &rejected, false),
                &|_| usize::MAX,
                None,
                super::unfetchable,
                |_, _, reqs| Ok(reqs.iter().map(|r| r.text.clone()).collect::<Vec<_>>()),
            )
            .unwrap();
        assert!(
            texts.len() == 1 && texts[0].contains("b:me{id}"),
            "{texts:#?}"
        );
    }

    /// Every part of the response for `query` with `variables` and `@defer` on, every
    /// request answered by `answer(body)`
    fn run_deferred(
        sdl: &str,
        query: &str,
        variables: &[u8],
        answer: impl Fn(&str) -> &'static str,
    ) -> (String, Vec<String>) {
        let planner = PlannerSchemas::new(sdl).unwrap();
        let program = planner
            .program(&input(&parse(query), &[], true), None, |_| usize::MAX, None)
            .unwrap();
        let mut run = crate::executor::execution::plan::OperationRun::new(
            &program,
            planner.schema(),
            variables,
        );
        use crate::executor::projection::defer::{Incremental, IncrementalFormat};
        let mut parts = Incremental::new(IncrementalFormat::Spec, program.blocks.len(), vec![]);
        let (mut out, mut sent) = (Vec::new(), Vec::new());
        while !run.is_done() {
            out.clear();
            run.prepare_ready_requests(&mut out);
            if out.is_empty() {
                break;
            }
            for prepared in out.drain(..) {
                let body = String::from_utf8(prepared.body).unwrap();
                let reply = answer(&body);
                sent.push(body);
                let request = run.request_of(prepared.ticket);
                // an empty reply: the request failed, as an HTTP error does
                if reply.is_empty() {
                    run.fail_with(prepared.ticket, br#"{"message":"HTTP 500"}"#);
                } else {
                    run.complete(prepared.ticket, bytes::Bytes::from_static(reply.as_bytes()));
                }
                // the errors go with the request they came with, as the pipeline does
                parts.take_errors(&mut run, Some(request));
            }
        }
        let mut payloads = Vec::new();
        while !parts.step(&mut run, None, &mut payloads) {}
        let all = payloads
            .into_iter()
            .map(|p| String::from_utf8(p).unwrap())
            .collect();
        (all, sent)
    }

    /// Every payload for `query`, the requests answered in order except the `slow`th one, which
    /// comes last. `None` when there are fewer requests.
    fn deferred_with_a_slow_request(
        planner: &PlannerSchemas,
        query: &str,
        slow: usize,
        reply: &'static str,
    ) -> Option<String> {
        use crate::executor::projection::defer::{Incremental, IncrementalFormat};
        let program = planner
            .program(&input(&parse(query), &[], true), None, |_| usize::MAX, None)
            .unwrap();
        let mut run =
            crate::executor::execution::plan::OperationRun::new(&program, planner.schema(), b"{}");
        let mut parts = Incremental::new(IncrementalFormat::Spec, program.blocks.len(), vec![]);
        let (mut ready, mut payloads) = (Vec::new(), Vec::new());
        let (mut sent, mut held) = (0, None);
        loop {
            let mut new = Vec::new();
            run.prepare_ready_requests(&mut new);
            for prepared in new {
                if sent == slow {
                    held = Some(prepared);
                } else {
                    ready.push(prepared);
                }
                sent += 1;
            }
            let next = if ready.is_empty() {
                held.take()
            } else {
                Some(ready.remove(0))
            };
            let Some(prepared) = next else { break };
            run.complete(prepared.ticket, bytes::Bytes::from_static(reply.as_bytes()));
            loop {
                let before = payloads.len();
                if parts.step(&mut run, None, &mut payloads) || payloads.len() == before {
                    break;
                }
            }
        }
        let text = |p| String::from_utf8(p).unwrap();
        (sent > slow).then(|| payloads.into_iter().map(text).collect())
    }

    const REVIEW_SDL: &str = r#"
schema @link(url: "https://specs.apollo.dev/link/v1.0") @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION) { query: Query }
directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
scalar join__FieldSet
scalar link__Import
enum link__Purpose { SECURITY EXECUTION }
enum join__Graph { A @join__graph(name: "a", url: "http://a") B @join__graph(name: "b", url: "http://b") C @join__graph(name: "c", url: "http://c") }
type Query @join__type(graph: A) @join__type(graph: B) @join__type(graph: C) { review: Review @join__field(graph: A) }
type Review @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  owner: Owner @join__field(graph: A) @join__field(graph: B, external: true)
  stars: Int @join__field(graph: B)
  rank: Int @join__field(graph: B, requires: "owner { region }")
}
type Owner @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  name: String @join__field(graph: B)
  region: String @join__field(graph: B, external: true) @join__field(graph: C)
}
"#;

    /// A part never goes out before a request that writes one of its fields, whichever part that
    /// request was planned for.
    #[test]
    fn a_part_waits_for_every_request_that_writes_its_fields() {
        let planner = PlannerSchemas::new(REVIEW_SDL).unwrap();
        // the same for every request, each reads what it asked for
        let reply = r#"{"data":{"review":{"__typename":"Review","id":"r","owner":{"__typename":"Owner","id":"o"}},"_entities":[{"__typename":"Review","stars":5,"rank":3,"name":"Ann","region":"EU"}],"_e0":[{"__typename":"Review","stars":5,"rank":3,"name":"Ann","region":"EU"}],"_e1":[{"__typename":"Review","stars":5,"rank":3,"name":"Ann","region":"EU"}]}}"#;
        for query in [
            // the first part reads it, before or after the deferred copy
            "{ review { ... @defer { owner { name } } owner { name } } }",
            "{ review { owner { name } ... @defer { owner { name } } } }",
            // two parts, one of them with more in it
            "{ review { ... @defer { owner { name } } ... @defer { stars owner { name } } } }",
            "{ review { ... @defer { stars owner { name } } ... @defer { owner { name } } } }",
            "{ review { ... @defer { owner { name } ... @defer { stars owner { name } } } } }",
            // one fragment twice, once inside another part
            "{ review { ...N @defer ... @defer { stars ...N @defer } } } fragment N on Review { stars owner { name } }",
            // parts at the root
            "{ ... @defer { review { owner { name } } } ... @defer { review { owner { name } } __typename } }",
            "{ ... @defer { review { owner { name } } } ... @defer { __typename ... @defer { review { owner { name } } } } }",
            // the way to the request goes through a field only the planner added
            "{ review { id ... @defer { rank } ... @defer { id rank } } }",
        ] {
            let mut slow = 0;
            while let Some(all) = deferred_with_a_slow_request(&planner, query, slow, reply) {
                assert!(!all.contains("null"), "{query}, request {slow} last: {all}");
                assert!(all.ends_with(r#""hasNext":false}"#), "{query}: {all}");
                slow += 1;
            }
            assert!(slow > 1, "{query}");
        }
    }

    const SHARED_ENTITY_SDL: &str = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") B @join__graph(name: "b", url: "") }
type Query @join__type(graph: A) { posts: [Post] @join__field(graph: A) feed: [Item] @join__field(graph: A) }
union Item @join__type(graph: A) @join__unionMember(graph: A, member: "Post") @join__unionMember(graph: A, member: "Ad") = Post | Ad
type Post @join__type(graph: A, key: "id") { id: ID! author: Author }
type Ad @join__type(graph: A, key: "id") { id: ID! author: Author }
type Author @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") { id: ID! bio: Bio @join__field(graph: B) }
type Bio @join__type(graph: B) { text: String lang: String }
"#;

    /// Two posts by one author share the author's fetched data. Parts nested below both posts
    /// each deliver their own place: one that went out for the first post isn't one that went
    /// out for the second.
    #[test]
    fn a_part_is_only_sent_at_the_place_it_went_out_for() {
        let reply = |body: &str| {
            if body.contains("_entities") {
                r#"{"data":{"_entities":[{"bio":{"text":"T","lang":"L"}}]}}"#
            } else {
                r#"{"data":{"posts":[{"id":"1","author":{"__typename":"Author","id":"x"}},{"id":"2","author":{"__typename":"Author","id":"x"}}],"feed":[{"__typename":"Post","author":{"__typename":"Author","id":"x"}},{"__typename":"Ad","author":{"__typename":"Author","id":"x"}}]}}"#
            }
        };
        for (query, texts) in [
            ("{ posts { id ... @defer { author { bio { ... @defer { text } ... @defer { text lang } } } } } }", 2),
            ("{ feed { ... on Post { author { bio { ... @defer { text } } } } ... on Ad { author { bio { ... @defer { text lang } } } } } }", 2),
            ("{ feed { ... on Post { ... @defer { author { bio { ... @defer { text } } } } } ... on Ad { ... @defer { author { bio { ... @defer { text lang } } } } } } }", 2),
        ] {
            let (all, _) = run_deferred(SHARED_ENTITY_SDL, query, b"{}", reply);
            assert_eq!(all.matches(r#""text":"T""#).count(), texts, "{query}: {all}");
        }
    }

    /// A deferred copy of a root field that gets more from the first part's request: a @fromContext
    /// argument below it still has its value selected.
    #[test]
    fn a_deferred_copy_of_a_root_field_selects_the_context_below_it() {
        let sdl =
            std::fs::read_to_string("fixture/tests/context-basic.supergraph.graphql").unwrap();
        let fast = PlannerSchemas::new(&sdl).unwrap();
        let program = fast
            .program(
                &input(
                    &parse(
                        "{ ... @defer { users { wrapper { txs { required } } } } users { id } }",
                    ),
                    &[],
                    true,
                ),
                None,
                |_| usize::MAX,
                None,
            )
            .unwrap();
        let first = String::from_utf8_lossy(&program.requests[0].body_prefix).into_owned();
        assert!(first.contains("currency"), "{first}");
    }

    /// A deferred root field right in its fragment isn't under the condition of another copy.
    #[test]
    fn a_deferred_root_field_stays_out_of_another_copys_condition() {
        let sdl = std::fs::read_to_string("fixture/tests/simple-requires-args.supergraph.graphql")
            .unwrap();
        let query = "query($a: Boolean!, $b: Boolean!) { test @include(if: $a) { id } ... @defer { ... @include(if: $b) { test { name } test { otherField(arg: 2) } } test { name } } }";
        let (all, sent) = run_deferred(&sdl, query, br#"{"a":false,"b":false}"#, |body| {
            assert!(body.contains("} test{"), "{body}");
            r#"{"data":{"test":{"__typename":"Test","id":"1","name":"N"}}}"#
        });
        assert!(all.contains(r#""name":"N""#), "{all} {sent:?}");
    }

    /// The path to a @fromContext field goes through the copy of its parent that's always there,
    /// not through one with a `@skip` of its own.
    #[test]
    fn a_context_field_isnt_under_the_condition_of_another_copy_of_its_parent() {
        let sdl =
            std::fs::read_to_string("fixture/tests/context-outer.supergraph.graphql").unwrap();
        let query = "query($a: Boolean!) { outer { user { ... @defer { wrapper { txs @skip(if: $a) { base } txs { amount } } } } } }";
        let fast = PlannerSchemas::new(&sdl).unwrap();
        let program = fast
            .program(&input(&parse(query), &[], true), None, |_| usize::MAX, None)
            .unwrap();
        let bodies: String = program
            .requests
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body_prefix).into_owned())
            .collect();
        assert!(bodies.contains("amount"), "{bodies}");
        assert!(!bodies.contains("@skip(if:$a){amount"), "{bodies}");
    }

    /// The nearest object that sets a context is found below a type condition on a union too.
    #[test]
    fn a_context_is_read_from_the_nearest_object_below_a_union() {
        let sdl =
            std::fs::read_to_string("fixture/tests/context-basic.supergraph.graphql").unwrap();
        let query =
            "{ viewer { ... on User { ... @defer { child { wrapper { txs { amount } } } } } } }";
        let (_, sent) = run_deferred(&sdl, query, b"{}", |body| {
            if body.contains("_entities") {
                r#"{"data":{"_entities":[{"child":{"currency":"EUR","wrapper":{"txs":[{"__typename":"Transaction","id":"1"}]}}}]}}"#
            } else {
                r#"{"data":{"viewer":{"__typename":"User","id":"1","currency":"USD"}}}"#
            }
        });
        assert!(
            sent.iter().any(|body| body.contains("\"EUR\"")),
            "{sent:#?}"
        );
    }

    /// `@defer` is a hint: what plans without it plans with it.
    #[test]
    fn an_operation_that_plans_without_defer_plans_with_it() {
        let sdl = std::fs::read_to_string("fixture/tests/shared-root.supergraph.graphql").unwrap();
        for query in [
            "{ ...A @defer ...A } fragment A on Query { product { category { name } ... { name { brand } } } }",
            "{ product { category { name } ... { name { brand } } } ... @defer { product { category { name } ... { name { brand } } } } }",
            "{ product { category { name } ... on Product { name { brand } } } ... @defer { product { ... on Product { name { brand } } category { name } } } }",
        ] {
            let (all, _) = run_deferred(&sdl, query, b"{}", |_| {
                r#"{"data":{"product":{"category":{"name":"C"},"name":{"brand":"B"}}}}"#
            });
            assert!(all.contains(r#""brand":"B""#) && all.contains(r#""name":"C""#), "{query}: {all}");
        }
    }

    /// Requests for one path can be for different objects: the one that gets `c` for a `Q` isn't
    /// what a part that reads the `c` of a `P` waits for.
    #[test]
    fn a_part_waits_for_the_request_of_its_own_object_type() {
        let sdl = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") B @join__graph(name: "b", url: "") C @join__graph(name: "c", url: "") }
type Query @join__type(graph: A) { u: U @join__field(graph: A) }
union U @join__type(graph: A) @join__unionMember(graph: A, member: "P") @join__unionMember(graph: A, member: "Q") = P | Q
type P @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") { id: ID! n: N @join__field(graph: B) }
type Q @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") { id: ID! n: N @join__field(graph: B) }
type N @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") { id: ID! c: Int! @join__field(graph: C) }
"#;
        let planner = PlannerSchemas::new(sdl).unwrap();
        let u = "u { ... on Q @defer { n { c } } ... on P { n { id ... @defer { c } } } }";
        let query = format!("{{ ... @defer {{ {u} }} ... @defer {{ {u} }} }}");
        let reply = r#"{"data":{"u":{"__typename":"P","id":"p"},"_entities":[{"n":{"__typename":"N","id":"n"},"c":5}]}}"#;
        let mut slow = 0;
        while let Some(all) = deferred_with_a_slow_request(&planner, &query, slow, reply) {
            assert!(all.contains("\"c\":5"), "request {slow} slow: {all}");
            assert!(!all.contains("null"), "request {slow} slow: {all}");
            slow += 1;
        }
        assert!(slow > 2);
    }

    /// One fragment under two types of a union: the requests below its deferred field are sent for
    /// the objects under either type.
    #[test]
    fn a_nested_deferred_request_is_sent_under_every_type() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") B @join__graph(name: "b", url: "") }
type Query @join__type(graph: A) { feed: Item @join__field(graph: A) }
union Item @join__type(graph: A) @join__unionMember(graph: A, member: "Post") @join__unionMember(graph: A, member: "Ad") = Post | Ad
type Post @join__type(graph: A) { page: Page }
type Ad @join__type(graph: A) { page: Page }
type Page @join__type(graph: A, key: "id") { id: ID! owner: Owner }
interface Owner @join__type(graph: A) @join__type(graph: B) { id: ID! name: String @join__field(graph: B) }
type Person implements Owner @join__implements(graph: A, interface: "Owner") @join__implements(graph: B, interface: "Owner") @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") { id: ID! name: String @join__field(graph: B) }
"#;
        let query = "{ feed { ... on Post { page { ...F } } ... on Ad { page { __typename ...F } } } } fragment F on Page { ... @defer { owner { name } } }";
        for ty in ["Post", "Ad"] {
            let (all, sent) = run_deferred(SDL, query, b"{}", |body| {
                if body.contains("on Person{name}") {
                    r#"{"data":{"_entities":[{"name":"Ann"}]}}"#
                } else if body.contains("_entities") {
                    r#"{"data":{"_entities":[{"owner":{"__typename":"Person","id":"o"}}]}}"#
                } else if ty == "Ad" {
                    r#"{"data":{"feed":{"__typename":"Ad","page":{"__typename":"Page","id":"p"}}}}"#
                } else {
                    r#"{"data":{"feed":{"__typename":"Post","page":{"__typename":"Page","id":"p"}}}}"#
                }
            });
            assert!(all.contains("Ann"), "{ty}: {all} {sent:#?}");
        }
    }

    // the same fields for every type A's `Media` has are asked for on `Media` itself. `Paper` is
    // only in B, A doesn't know it
    #[test]
    fn fragments_for_every_type_of_an_interface_become_one() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) @join__type(graph: B) {
  media: [Media] @join__field(graph: A)
  either: [Either] @join__field(graph: A)
  papers: [Media] @join__field(graph: B)
}
union Either @join__type(graph: A) @join__unionMember(graph: A, member: "Book") @join__unionMember(graph: A, member: "Movie") = Book | Movie
interface Media @join__type(graph: A) @join__type(graph: B) { id: ID title: String cover(size: Int): String next: Media @join__field(graph: A) tag: String @join__field(graph: B) }
type Book implements Media @join__type(graph: A) @join__type(graph: B) @join__implements(graph: A, interface: "Media") @join__implements(graph: B, interface: "Media") { id: ID! title: String cover(size: Int): String next: Media @join__field(graph: A) tag: String }
type Movie implements Media @join__type(graph: A) @join__type(graph: B) @join__implements(graph: A, interface: "Media") @join__implements(graph: B, interface: "Media") { id: ID title: String cover(size: Int, dark: Boolean): String next: Media @join__field(graph: A) tag: String }
type Paper implements Media @join__type(graph: B) @join__implements(graph: B, interface: "Media") { id: ID title: String cover(size: Int): String next: Media tag: String }
"#;
        for (query, want) in [
            // one selection
            ("{ media { ... on Book { title } ... on Movie { title } } }", "{media{title __typename}}"),
            ("{ media { ... on Book { t: title } title ... on Movie { t: title } } }", "{media{t:title title __typename}}"),
            (
                "{ media { ... on Book { next { ... on Book { title } ... on Movie { title } } } ... on Movie { next { title } } } }",
                "{media{next{title __typename} __typename}}",
            ),
            (
                "query($a: Boolean!) { media { ... on Book @include(if: $a) { title } ... on Movie @include(if: $a) { title } } }",
                "query($a:Boolean!){media{...on Media @include(if:$a){title} __typename}}",
            ),
            // not every type
            ("{ media { ... on Book { title } } }", "{media{...on Book{title} __typename}}"),
            ("{ papers { ... on Book { title } ... on Movie { title } } }", "{papers{...on Book{title} ...on Movie{title} __typename}}"),
            // no interface
            ("{ either { ... on Book { title } ... on Movie { title } } }", "{either{...on Book{title} ...on Movie{title} __typename}}"),
            // another alias, other conditions
            ("{ media { ... on Book { t: title } ... on Movie { title } } }", "{media{...on Book{t:title} ...on Movie{title} __typename}}"),
            (
                "query($a: Boolean!) { media { ... on Book @include(if: $a) { title } ... on Movie @skip(if: $a) { title } } }",
                "query($a:Boolean!){media{...on Book @include(if:$a){title} ...on Movie @skip(if:$a){title} __typename}}",
            ),
            // `tag` isn't on A's `Media`, `cover` has other arguments on `Movie`, `id` another type on `Book`
            ("{ media { ... on Book { tag } ... on Movie { tag } } }", "{media{...on Book{tag} ...on Movie{tag} __typename}}"),
            ("{ media { ... on Book { cover(size: 1) } ... on Movie { cover(size: 1) } } }", "{media{...on Book{cover(size:1)} ...on Movie{cover(size:1)} __typename}}"),
            ("{ media { ... on Book { id } ... on Movie { id } } }", "{media{...on Book{id} ...on Movie{id__Movie:id} __typename}}"),
        ] {
            assert_eq!(request_texts(SDL, query), [want], "{query}");
        }
    }

    /// However many ways there are down through fragments that spread the next one at two depths, the
    /// walk goes over each layout once. Past its limit the walk gives up: nothing is deferred then, and nothing is lost.
    #[test]
    fn the_walk_for_the_waits_is_bounded() {
        use crate::executor::program::waits::STEPS;
        // with a way back to the review
        let field = "  name: String @";
        let sdl = REVIEW_SDL.replace(
            field,
            &format!("  review: Review @join__field(graph: A)\n{field}"),
        );
        let planner = PlannerSchemas::new(&sdl).unwrap();
        let steps = |levels: usize| {
            let mut query =
                "{ review { id ... @defer { ...F0 } ... @defer { id ...F0 } } }".to_string();
            for i in 0..levels {
                query += &format!(
                    " fragment F{i} on Review {{ owner {{ review {{ ...F{0} }} }} ...F{0} }}",
                    i + 1
                );
            }
            query += &format!(" fragment F{levels} on Review {{ stars owner {{ name }} }}");
            let doc = parse(&query);
            let program = planner
                .program(&input(&doc, &[], true), None, |_| usize::MAX, None)
                .unwrap();
            let entries = program.layouts.iter().map(|l| l.entries.len());
            (STEPS.get().1, entries.sum::<usize>())
        };
        for levels in [6, 12] {
            let (taken, entries) = steps(levels);
            assert!(
                taken > 0 && taken < 4 * entries,
                "{levels} levels: {taken} steps, {entries} entries"
            );
        }

        let query =
            "{ review { ... @defer { stars owner { name } } ... @defer { rank owner { name } } } }";
        let reply = r#"{"data":{"review":{"__typename":"Review","id":"r","owner":{"__typename":"Owner","id":"o"}},"_entities":[{"__typename":"Review","stars":5,"rank":3,"name":"Ann"}],"_e0":[{"__typename":"Review","stars":5,"rank":3,"name":"Ann"}],"_e1":[{"__typename":"Review","stars":5,"rank":3,"name":"Ann"}]}}"#;
        let deferred = || {
            let doc = parse(query);
            let program = planner.program(&input(&doc, &[], true), None, |_| usize::MAX, None);
            program.unwrap().deferred_requests.len()
        };
        assert!(deferred() > 0);
        let (limit, taken) = STEPS.get();
        for max in 1..=taken {
            STEPS.set((max, 0));
            assert_eq!(deferred(), 0, "at most {max} steps");
        }
        let all = deferred_with_a_slow_request(&planner, query, 0, reply).unwrap();
        STEPS.set((limit, 0));
        assert!(!all.contains("null"), "{all}");
        for value in ["\"stars\":5", "\"rank\":3", "\"name\":\"Ann\""] {
            assert!(all.contains(value), "{value} in {all}");
        }
    }

    /// A part with a request of its own doesn't wait for another part's that writes the same
    /// field. `@defer(if:)` plans that field under one of two opposite conditions.
    #[test]
    fn a_part_with_its_own_request_doesnt_wait_for_another() {
        let planner = PlannerSchemas::new(REVIEW_SDL).unwrap();
        for query in [
            "query($d: Boolean) { review { ... @defer { stars } ... @defer { owner { name } } ... @defer(if: $d) { stars } } }",
            "query($d: Boolean!) { review { id ... @defer(if: $d) { stars } } ... @defer { review { id ... @defer(if: $d) { stars } } } }",
        ] {
            let program = planner
                .program(&input(&parse(query), &[], true), None, |_| usize::MAX, None)
                .unwrap();
            let mut requests: Vec<u32> = program
                .deferred_requests
                .iter()
                .map(|d| d.request)
                .collect();
            requests.sort_unstable();
            let all = requests.len();
            requests.dedup();
            assert_eq!(all, requests.len(), "{query}: {:?}", program.deferred_requests);
        }
    }

    /// `run_deferred` with plugin hooks: `end` stands in for the end hooks (it gets the primary
    /// fetches' errors), each `_entities` reply comes with errors at `entity_errors` (JSON paths).
    /// Gives every payload, and the messages each `on_graphql_error` pass got: (for the primary
    /// part's own errors, messages)
    fn hooked_run(
        sdl: &str,
        query: &str,
        answer: impl Fn(&str) -> &'static str,
        entity_errors: &[&str],
        end: impl FnMut(&mut Vec<crate::executor::response::graphql_error::GraphQLError>) + Send,
    ) -> (String, Vec<(bool, Vec<String>)>) {
        hooked_run_with(
            sdl,
            query,
            answer,
            entity_errors,
            vec![],
            end,
            |_| {},
            |_| {},
        )
    }

    use crate::executor::response::graphql_error::GraphQLError as HookError;

    #[allow(clippy::too_many_arguments)]
    fn hooked_run_with(
        sdl: &str,
        query: &str,
        answer: impl Fn(&str) -> &'static str,
        entity_errors: &[&str],
        initial: Vec<HookError>,
        mut end: impl FnMut(&mut Vec<HookError>) + Send,
        edit: impl Fn(&mut HookError) + Sync,
        record: impl Fn(&[HookError]) + Send + Sync,
    ) -> (String, Vec<(bool, Vec<String>)>) {
        use crate::executor::projection::defer::{Hooks, Incremental, IncrementalFormat};
        use crate::executor::response::graphql_error::GraphQLError;
        let planner = PlannerSchemas::new(sdl).unwrap();
        let program = planner
            .program(&input(&parse(query), &[], true), None, |_| usize::MAX, None)
            .unwrap();
        let mut run =
            crate::executor::execution::plan::OperationRun::new(&program, planner.schema(), b"{}");
        let mut parts = Incremental::new(IncrementalFormat::Spec, program.blocks.len(), initial);
        parts.record = Some(&record);
        // Give each pass a different status so we can see which set the head.
        let mut passes: Vec<(bool, Vec<String>)> = Vec::new();
        let mut error = |mut e: GraphQLError, status: http::StatusCode| {
            let i = if status == http::StatusCode::OK {
                passes.push((false, Vec::new()));
                passes.len() - 1
            } else {
                usize::from(status.as_u16() - 400)
            };
            passes[i].1.push(e.message.clone());
            edit(&mut e);
            (e, http::StatusCode::from_u16(400 + i as u16).unwrap())
        };
        let (mut out, mut payloads) = (Vec::new(), Vec::new());
        for _ in 0..100 {
            out.clear();
            run.prepare_ready_requests(&mut out);
            for prepared in out.drain(..) {
                let body = String::from_utf8(prepared.body).unwrap();
                let request = run.request_of(prepared.ticket);
                run.complete(
                    prepared.ticket,
                    bytes::Bytes::from_static(answer(&body).as_bytes()),
                );
                if body.contains("_entities") {
                    for (n, path) in entity_errors.iter().enumerate() {
                        run.error(format!(r#"{{"message":"boom{n}","path":{path}}}"#).as_bytes());
                    }
                }
                parts.take_errors(&mut run, Some(request));
            }
            let mut primary = |_: &mut crate::executor::execution::plan::OperationRun<'_, '_>,
                               mut errors: Vec<GraphQLError>,
                               members: Vec<u8>,
                               _| {
                end(&mut errors);
                Some((errors, members, None))
            };
            let hooks = Hooks {
                primary: &mut primary,
                error: &mut error,
            };
            if parts.step(&mut run, Some(hooks), &mut payloads) {
                break;
            }
        }
        let all = payloads
            .into_iter()
            .map(|p| String::from_utf8(p).unwrap())
            .collect();
        if parts.status != http::StatusCode::OK {
            passes[usize::from(parts.status.as_u16() - 400)].0 = true;
        }
        (all, passes)
    }

    const USERS_DEFER: &str = "{ users { id ... @defer { name } } }";

    #[test]
    fn deferred_ready_siblings_share_one_update() {
        use crate::executor::projection::defer::{Incremental, IncrementalFormat};
        let planner = PlannerSchemas::new(r#"
          schema { query: Query }
          enum join__Graph { A @join__graph(name:"a", url:"") B @join__graph(name:"b", url:"") C @join__graph(name:"c", url:"") }
          type Query @join__type(graph:A) @join__type(graph:B) @join__type(graph:C) {
            slow:Int @join__field(graph:A) a:Int @join__field(graph:B) b:Int @join__field(graph:C)
          }
        "#).unwrap();
        let q = parse("{ slow ... @defer { a } ... @defer { b } }");
        let program = planner
            .program(&input(&q, &[], true), None, |_| usize::MAX, None)
            .unwrap();
        let mut run =
            crate::executor::execution::plan::OperationRun::new(&program, planner.schema(), b"{}");
        let mut parts = Incremental::new(IncrementalFormat::Spec, program.blocks.len(), vec![]);
        let mut requests = vec![];
        run.prepare_ready_requests(&mut requests);
        assert_eq!(requests.len(), 3);
        requests.sort_by_key(|r| String::from_utf8_lossy(&r.body).contains("slow"));
        let mut out = vec![];
        for r in requests {
            let service = &program.requests[run.request_of(r.ticket) as usize].sg_name;
            let data = match service.as_ref() {
                "a" => r#"{"data":{"slow":0}}"#,
                "b" => r#"{"data":{"a":1}}"#,
                "c" => r#"{"data":{"b":2}}"#,
                _ => unreachable!(),
            };
            run.complete(r.ticket, bytes::Bytes::from_static(data.as_bytes()));
            parts.step(&mut run, None, &mut out);
        }
        assert_eq!(out.len(), 1);
        assert!(parts.ready);
        assert!(parts.step(&mut run, None, &mut out));
        assert_eq!(out.len(), 2);
        let update = String::from_utf8(out.pop().unwrap()).unwrap();
        assert!(
            update.contains("\"a\":1")
                && update.contains("\"b\":2")
                && update.contains("\"hasNext\":false"),
            "{update}"
        );
    }

    #[test]
    fn deferred_status_stays_with_its_hook_batch() {
        let (body, passes) = hooked_run_with(
            ME_AND_NAME,
            USERS_DEFER,
            users_reply,
            &[],
            vec![],
            |errors| errors.extend([user_error(0, "name"), user_error(1, "name")]),
            |e| {
                if e.message == "error1" {
                    e.path = user_error(1, "id").path
                }
            },
            |_| {},
        );
        assert!(
            body.find("error1").unwrap() < body.find("incremental").unwrap(),
            "{body}"
        );
        assert_eq!(passes, [(false, vec!["error0".into(), "error1".into()])]);
    }

    #[test]
    fn deferred_hooks_visit_held_before_primary() {
        let (_, passes) = hooked_run(ME_AND_NAME, USERS_DEFER, users_reply, &[], |errors| {
            errors.extend([user_error(0, "id"), user_error(1, "name")]);
        });
        assert_eq!(
            passes,
            [
                (false, vec!["error1".into()]),
                (true, vec!["error0".into()])
            ]
        );
    }

    #[test]
    fn deferred_primary_error_order() {
        let sdl = ME_AND_NAME.replace("me: User", "color: Color me: User")
            + "\nenum Color @join__type(graph:A) { RED BLUE }";
        let (body, _) = hooked_run(
            &sdl,
            "{ color users { id ... @defer { name } } }",
            |b| {
                if b.contains("_entities") {
                    users_reply(b)
                } else {
                    r#"{"data":{"color":"OLD","users":[{"__typename":"User","id":"1"}]}}"#
                }
            },
            &[],
            |errors| errors.push(user_error(0, "id")),
        );
        assert!(
            body.find("error0").unwrap() < body.find("not a valid enum value").unwrap(),
            "{body}"
        );
    }

    #[test]
    fn deferred_enum_errors_check_linear_number_of_paths() {
        use crate::executor::projection::defer::{Hooks, Incremental, IncrementalFormat, MATCHES};
        let planner = PlannerSchemas::new(
            r#"
          schema { query: Query }
          enum join__Graph { A @join__graph(name:"a", url:"") }
          type Query @join__type(graph:A) { users:[User] }
          type User @join__type(graph:A) { id:ID name:Color }
          enum Color @join__type(graph:A) { RED BLUE }
        "#,
        )
        .unwrap();
        let program = planner
            .program(
                &input(&parse(USERS_DEFER), &[], true),
                None,
                |_| usize::MAX,
                None,
            )
            .unwrap();
        let mut run =
            crate::executor::execution::plan::OperationRun::new(&program, planner.schema(), b"{}");
        let mut requests = vec![];
        run.prepare_ready_requests(&mut requests);
        assert_eq!(requests.len(), 1);
        let users = vec![r#"{"id":"1","name":"OLD"}"#; 10_000].join(",");
        run.complete(
            requests.pop().unwrap().ticket,
            format!(r#"{{"data":{{"users":[{users}]}}}}"#).into(),
        );
        for hooked in [false, true] {
            let mut parts = Incremental::new(IncrementalFormat::Spec, program.blocks.len(), vec![]);
            let mut out = vec![];
            MATCHES.set(0);
            assert!(!parts.step(&mut run, None, &mut out));
            let hooks = Hooks {
                primary: &mut |_, _, _, _| unreachable!(),
                error: &mut |e, status| (e, status),
            };
            assert!(parts.step(&mut run, hooked.then_some(hooks), &mut out));
            let data = String::from_utf8(out.pop().unwrap()).unwrap();
            assert_eq!(data.matches("not a valid enum value").count(), 10_000);
            assert!(data.contains(r#""path":["users",9999,"name"]"#));
            assert!(MATCHES.get() <= 40_000);
        }
    }

    const BUMP: &str = r#"
      schema { query: Query mutation: Mutation }
      enum join__Graph { A @join__graph(name:"a", url:"") }
      type Query @join__type(graph:A) { ping: Int }
      type Mutation @join__type(graph:A) { bump: Int! }
    "#;

    // the guarded spreads are off, the bare ones collect into one `bump`: it runs, once
    // (a fragment's field is the same field at each spread, the guarded spread's copy
    // isn't the bare one)
    #[test]
    fn guarded_spreads_keep_a_bare_mutation_copy() {
        let frags = "fragment A on Mutation{bump} fragment B on Mutation{bump}";
        let bodies = [
            "...A @include(if:$a) ...B @include(if:$b) ...A ...B",
            "...B @include(if:$b) ...A @include(if:$a) ...B ...A",
            "...A @include(if:$a) ...A ...B",
            "...A ...A ...B ...B",
        ];
        let vars = [
            r#"{"a":false,"b":false}"#,
            r#"{"a":true,"b":false}"#,
            r#"{"a":false,"b":true}"#,
            r#"{"a":true,"b":true}"#,
        ];
        for (body, vars) in bodies.iter().flat_map(|b| vars.map(|v| (b, v))) {
            let q = format!("mutation M($a:Boolean!,$b:Boolean!){{ {body} }} {frags}");
            // one request: the subgraph collects every included copy into one `bump`
            let (body, sent) =
                run_with_vars(BUMP, &q, vars.as_bytes(), |_| r#"{"data":{"bump":1}}"#);
            assert_eq!(sent.len(), 1, "{q} {vars} {sent:?}");
            assert!(body.contains(r#""bump":1"#), "{q} {vars} {body} {sent:?}");
        }
    }

    // 2,000 copies of one mutation field are one field, planned in one request
    #[test]
    fn many_copies_of_a_mutation_field_plan_once() {
        let q = format!("mutation {{ {} }}", "bump ".repeat(2_000));
        let texts = request_texts(BUMP, &q);
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert_eq!(texts[0].matches("bump").count(), 1, "{texts:?}");
    }

    #[test]
    fn mutation_fallback_guards_keep_written_order() {
        let sdl = r#"
          schema { query: Query mutation: Mutation }
          enum join__Graph { A @join__graph(name:"a", url:"") }
          type Query @join__type(graph:A) { ping: Int }
          type Mutation @join__type(graph:A) { add(n:Int!): Int! }
        "#;
        for q in [
            "mutation($a:Boolean!){... on Mutation @include(if:$a){x:add(n:1) z:add(n:100)} x:add(n:1) y:add(n:10) z:add(n:100)}",
            "mutation($a:Boolean!,$b:Boolean!){x:add(n:1) @include(if:$a) @skip(if:$b) z:add(n:100) @include(if:$a) @skip(if:$b) x:add(n:1) y:add(n:10) z:add(n:100)}",
        ] {
            let texts = request_texts(sdl, q);
            assert_eq!(texts.len(), 1);
            let t = &texts[0];
            let last = |key| t.rfind(key).unwrap();
            assert!(last("x:add") < last("y:add") && last("y:add") < last("z:add"), "{t}");
        }
    }

    #[test]
    fn multipart_writer_errors_leave_head_status_alone() {
        let sdl = ME_AND_NAME.replace("me: User", "color: Color me: User")
            + "\nenum Color @join__type(graph:A) { RED BLUE }";
        let (body, passes) = hooked_run(
            &sdl,
            "{ color users { id ... @defer { name } } }",
            |body| {
                if body.contains("_entities") {
                    users_reply(body)
                } else {
                    r#"{"data":{"color":"OLD","users":[{"__typename":"User","id":"1"},{"__typename":"User","id":"2"}]}}"#
                }
            },
            &[],
            |_| {},
        );
        assert!(body.contains("not a valid enum value"), "{body}");
        assert!(passes.iter().all(|(own, _)| !own), "{passes:?}");
    }

    #[test]
    fn deferred_hook_moves_error_to_another_item() {
        let (body, _) = hooked_run_with(
            ME_AND_NAME,
            USERS_DEFER,
            users_reply,
            &[r#"["users",0,"name"]"#],
            vec![],
            |_| {},
            |e| e.path = user_error(1, "name").path,
            |_| {},
        );
        assert!(body.contains(r#""id":"1","data":{"name":"b"},"errors":[{"message":"boom0","path":["users",1,"name"]"#), "{body}");
    }

    #[test]
    fn primary_hook_moves_error_into_pending_selection() {
        let (body, _) = hooked_run_with(
            ME_AND_NAME,
            USERS_DEFER,
            users_reply,
            &[],
            vec![user_error(0, "id")],
            |_| {},
            |e| e.path = user_error(1, "name").path,
            |_| {},
        );
        assert!(body.contains(r#""id":"1","data":{"name":"b"},"errors":[{"message":"error0","path":["users",1,"name"]"#), "{body}");
    }

    #[test]
    fn deferred_hook_path_survives_nested_announcement() {
        let (body, _) = hooked_run_with(
            ME_AND_NAME,
            "{ ... @defer { users { id ... @defer { name } } } }",
            users_reply,
            &[],
            vec![user_error(0, "id")],
            |_| {},
            |e| e.path = user_error(1, "name").path,
            |_| {},
        );
        assert!(
            body.contains(
                r#""data":{"name":"b"},"errors":[{"message":"error0","path":["users",1,"name"]"#
            ),
            "{body}"
        );
    }

    #[test]
    fn deferred_writer_hook_moves_enum_error_to_another_item() {
        let sdl = ME_AND_NAME.replace("name: String", "name: Color")
            + "\nenum Color @join__type(graph:B) { RED BLUE }";
        let (body, _) = hooked_run_with(
            &sdl,
            USERS_DEFER,
            |body| {
                if body.contains("_entities") {
                    r#"{"data":{"_entities":[{"name":"OLD"},{"name":"RED"}]}}"#
                } else {
                    users_reply(body)
                }
            },
            &[],
            vec![],
            |_| {},
            |e| e.path = user_error(1, "name").path,
            |_| {},
        );
        assert!(body.contains(r#""data":{"name":"RED"},"errors":[{"message":"Value is not a valid enum value","path":["users",1,"name"]"#), "{body}");
    }

    fn timeout_after_head(local: bool, key: &str) -> (usize, String) {
        use crate::executor::projection::defer::{Incremental, IncrementalFormat};
        let sdl = if local {
            ME_AND_NAME.replace(", key: \"id\"", "").replace(
                "name: String @join__field(graph: B)",
                "name: String @join__field(graph: A)",
            )
        } else {
            ME_AND_NAME.into()
        };
        let planner = PlannerSchemas::new(&sdl).unwrap();
        let program = planner
            .program(
                &input(&parse(USERS_DEFER), &[], true),
                None,
                |_| usize::MAX,
                None,
            )
            .unwrap();
        let make_run = || {
            crate::executor::execution::plan::OperationRun::new(&program, planner.schema(), b"{}")
        };
        let mut run = make_run();
        let mut parts = Incremental::new(IncrementalFormat::Spec, program.blocks.len(), vec![]);
        let mut out = vec![];
        run.prepare_ready_requests(&mut out);
        run.complete(
            out.pop().unwrap().ticket,
            bytes::Bytes::from_static(
                br#"{"data":{"users":[{"__typename":"User","id":"1","name":"a"}]}}"#,
            ),
        );
        let mut payloads = vec![];
        parts.step(&mut run, None, &mut payloads);
        if parts.ready {
            assert!(parts.step(&mut run, None, &mut payloads));
            return (
                payloads.len(),
                String::from_utf8(payloads.pop().unwrap()).unwrap(),
            );
        }
        let timeout = parts.fail_pending(
            &program,
            make_run,
            HookError::from("timeout"),
            &mut |mut errors| {
                errors.last_mut().unwrap().path = user_error(0, key).path;
                errors
            },
        );
        (
            payloads.len(),
            String::from_utf8(timeout.unwrap_or_default()).unwrap(),
        )
    }

    #[test]
    fn ready_deferred_data_survives_deadline_between_reads() {
        let (sent, body) = timeout_after_head(true, "name");
        assert_eq!(sent, 2);
        assert!(
            !body.contains("timeout") && body.contains(r#""name":"a""#),
            "{body}"
        );
    }

    #[test]
    fn deferred_timeout_keeps_selected_hook_path() {
        let (_, body) = timeout_after_head(false, "name");
        assert!(body.contains(r#""path":["users",0,"name"]"#), "{body}");
        let (_, body) = timeout_after_head(false, "internal");
        assert!(body.contains(r#""path":["users",0]"#), "{body}");
    }

    fn users_reply(body: &str) -> &'static str {
        if body.contains("_entities") {
            r#"{"data":{"_entities":[{"name":"a"},{"name":"b"}]}}"#
        } else {
            r#"{"data":{"users":[{"__typename":"User","id":"1"},{"__typename":"User","id":"2"}]}}"#
        }
    }

    fn user_error(i: usize, field: &str) -> HookError {
        sonic_rs::from_str(&format!(
            r#"{{"message":"error{i}","path":["users",{i},"{field}"]}}"#
        ))
        .unwrap()
    }

    #[test]
    fn deferred_error_without_a_live_parent_sets_the_primary_status() {
        let (body, passes) = hooked_run(
            ME_AND_NAME,
            USERS_DEFER,
            |body| {
                if body.contains("_entities") {
                    r#"{"data":{"_entities":[{"name":"b"}]}}"#
                } else {
                    r#"{"data":{"users":[null,{"__typename":"User","id":"2"}]}}"#
                }
            },
            &[],
            |errors| errors.push(user_error(0, "name")),
        );
        assert!(
            passes.contains(&(true, vec!["error0".into()])),
            "{passes:?} {body}"
        );
    }

    // an error the end hooks add for a live part goes out with it, its status isn't the head's
    #[test]
    fn end_hook_error_for_a_live_part_leaves_the_head_status_alone() {
        let (body, passes) = hooked_run(ME_AND_NAME, USERS_DEFER, users_reply, &[], |errors| {
            errors.push(user_error(0, "name"));
        });
        assert_eq!(passes, [(false, vec!["error0".into()])], "{body}");
    }

    // two errors of a later part, the hook moves the second to the primary part's `id`: the
    // status it set for the first doesn't come along
    #[test]
    fn error_moved_to_the_primary_part_leaves_the_head_status_alone() {
        let (body, passes) = hooked_run_with(
            ME_AND_NAME,
            USERS_DEFER,
            users_reply,
            &[],
            vec![],
            |errors| errors.extend([user_error(0, "name"), user_error(1, "name")]),
            |e| {
                if e.message == "error1" {
                    e.path = user_error(1, "id").path;
                }
            },
            |_| {},
        );
        assert!(body.contains(r#""path":["users",1,"id"]"#), "{body}");
        assert!(passes.iter().all(|(head, _)| !head), "{passes:?} {body}");
    }

    #[test]
    fn deferred_error_moved_by_end_hook_is_recorded_once() {
        let count = std::sync::atomic::AtomicUsize::new(0);
        let (body, _) = hooked_run_with(
            ME_AND_NAME,
            USERS_DEFER,
            users_reply,
            &[],
            vec![user_error(0, "id")],
            |errors| errors[0].path = user_error(0, "name").path,
            |_| {},
            |errors| {
                count.fetch_add(errors.len(), std::sync::atomic::Ordering::Relaxed);
            },
        );
        assert_eq!(count.into_inner(), 1, "{body}");
    }

    #[test]
    fn multipart_paths_are_trimmed_after_error_hooks() {
        let (body, _) = hooked_run_with(
            ME_AND_NAME,
            USERS_DEFER,
            users_reply,
            &[],
            vec![user_error(0, "id")],
            |_| {},
            |error| error.path = user_error(0, "internalName").path,
            |_| {},
        );
        assert!(
            body.contains(r#""path":["users",0]"#) && !body.contains("internalName"),
            "{body}"
        );
    }

    #[test]
    fn deferred_error_hooks_keep_arrival_order() {
        let (_, passes) = hooked_run(ME_AND_NAME, USERS_DEFER, users_reply, &[], |errors| {
            errors.extend([user_error(1, "name"), user_error(0, "name")]);
        });
        assert!(
            passes.contains(&(false, vec!["error1".into(), "error0".into()])),
            "{passes:?}"
        );
    }

    #[test]
    fn deferred_fetch_errors_are_hooked_in_order_and_trimmed_once() {
        let count = std::sync::atomic::AtomicUsize::new(0);
        let (body, passes) = hooked_run_with(
            ME_AND_NAME,
            USERS_DEFER,
            users_reply,
            &[r#"["users",1,"name"]"#, r#"["users",0,"name"]"#],
            vec![],
            |_| {},
            |error| error.path = user_error(usize::from(error.message == "boom0"), "internal").path,
            |errors| {
                count.fetch_add(errors.len(), std::sync::atomic::Ordering::Relaxed);
            },
        );
        assert_eq!(passes, [(false, vec!["boom0".into(), "boom1".into()])]);
        assert_eq!(count.into_inner(), 2);
        assert!(
            body.contains(r#""message":"boom0","path":["users",1]"#),
            "{body}"
        );
        assert!(
            body.contains(r#""message":"boom1","path":["users",0]"#),
            "{body}"
        );
    }

    const ME_AND_NAME: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) {
  me: User @join__field(graph: A)
  users: [User] @join__field(graph: A)
}
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  name: String @join__field(graph: B)
}
"#;

    const ME_AND_BIO: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { me: User @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  bio: String @join__field(graph: B)
  name: String @join__field(graph: B)
}
"#;

    // an error an end hook adds at a deferred field goes with that field's part, like the
    // fetches' ones there: it's no error of the primary part, its status doesn't count
    #[test]
    fn end_hook_error_at_a_deferred_field_goes_with_its_part() {
        use crate::executor::response::graphql_error::{
            GraphQLError, GraphQLErrorPath, GraphQLErrorPathSegment as Seg,
        };
        let (all, passes) = hooked_run(
            ME_AND_NAME,
            "{ me { id ... @defer { name } } }",
            |body| {
                if body.contains("_entities") {
                    r#"{"data":{"_entities":[{"name":"N"}]}}"#
                } else {
                    r#"{"data":{"me":{"__typename":"User","id":"1"}}}"#
                }
            },
            &[],
            |errors| {
                let mut error = GraphQLError::from("hooked");
                error.path = Some(GraphQLErrorPath {
                    segments: vec![Seg::String("me".into()), Seg::String("name".into())],
                });
                errors.push(error);
            },
        );
        let hooked = all.find("hooked").expect(&all);
        assert!(all.find("incremental").is_some_and(|i| i < hooked), "{all}");
        let own_hooked = passes
            .iter()
            .any(|(own, m)| *own && m.iter().any(|m| m == "hooked"));
        assert!(!own_hooked, "{passes:?}\n{all}");
    }

    // the errors of one deferred payload go through `on_graphql_error` in one pass, its status
    // carrying from one to the next, not a fresh pass per item's part
    #[test]
    fn deferred_payload_errors_go_through_the_hook_once() {
        let (all, passes) = hooked_run(
            ME_AND_NAME,
            "{ users { id ... @defer { name } } }",
            |body| {
                if body.contains("_entities") {
                    r#"{"data":{"_entities":[{"name":null},{"name":null}]}}"#
                } else {
                    r#"{"data":{"users":[{"__typename":"User","id":"1"},{"__typename":"User","id":"2"}]}}"#
                }
            },
            &[r#"["users",0,"name"]"#, r#"["users",1,"name"]"#],
            |_| {},
        );
        let later: Vec<_> = passes.iter().filter(|(own, _)| !own).collect();
        assert!(
            later.len() == 1 && later[0].1.len() == 2,
            "{passes:?}\n{all}"
        );
    }

    // a failed request for an object above the deferred part explains the null in it: no
    // extra non-null error, same as without `@defer`
    #[test]
    fn deferred_null_under_a_failed_ancestor_has_no_extra_error() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { user: User @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  profile: Profile @join__field(graph: A) @join__field(graph: B)
}
type Profile @join__type(graph: A) @join__type(graph: B) {
  id: ID @join__field(graph: A) @join__field(graph: B)
  bio: String! @join__field(graph: B)
}
"#;
        let q = "{ user { id profile { id ... @defer { bio } } } }";
        let (all, sent) = run_deferred(SDL, q, b"{}", |body| {
            if body.contains("_entities") {
                ""
            } else {
                r#"{"data":{"user":{"id":"1","__typename":"User","profile":{"id":"p1"}}}}"#
            }
        });
        assert!(sent.iter().any(|b| b.contains("_entities")), "{sent:#?}");
        assert!(all.contains("HTTP 500"), "{all}");
        assert!(!all.contains("NON_NULL_VIOLATION"), "{all}\n{sent:#?}");
    }

    // an item's null takes the whole list out of the primary part: the parts the items
    // before it announced go with it
    #[test]
    fn nulled_list_announces_no_parts() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { users: [User!] @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  name: String! @join__field(graph: A)
  bio: String @join__field(graph: B)
}
"#;
        let q = "{ users { id name ... @defer { bio } } }";
        let (all, sent) = run_deferred(SDL, q, b"{}", |body| {
            if body.contains("_entities") {
                r#"{"data":{"_entities":[{"bio":"b1"},{"bio":"b2"}]}}"#
            } else {
                r#"{"data":{"users":[{"__typename":"User","id":"1","name":"n1"},{"__typename":"User","id":"2","name":null}]}}"#
            }
        });
        assert!(all.contains(r#""users":null"#), "{all}\n{sent:#?}");
        assert!(!all.contains("pending"), "{all}\n{sent:#?}");
        assert!(!all.contains("incremental"), "{all}\n{sent:#?}");
    }

    // `Profile` has no key: B fills `nick` and `bio` through `User`, with the primary part's
    // requests
    const KEYLESS_PROFILE: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { me: User you: User users: [User] }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  profile: Profile
}
type Profile @join__type(graph: A) @join__type(graph: B) {
  pid: ID! @join__field(graph: A)
  nick: String @join__field(graph: B)
  bio: String! @join__field(graph: B)
  tags: [String!] @join__field(graph: B)
}
"#;

    const DOWN: &str = "";

    /// What a client, the plugins' error hook and the metrics saw of a `@defer` run
    #[derive(Default)]
    struct DeferredRun {
        payloads: Vec<String>,
        error_count: usize,
        hooked: Vec<String>,
        recorded: Vec<String>,
        status: http::StatusCode,
    }

    #[derive(Default)]
    struct DeferredRunOptions<'a> {
        /// (part of a request's text, path) of errors that come with its answer
        errors: &'a [(&'a str, &'a str)],
        masking: bool,
        /// `on_graphql_error`
        error_hook: Option<fn(&mut HookError)>,
        /// What the end hooks do to the errors
        end: Option<fn(&mut Vec<HookError>)>,
        legacy: bool,
    }

    /// `query` run with multipart parts, `answer` giving each request's body, `DOWN` for one
    /// that fails with an error of its subgraph
    fn deferred_run(
        sdl: &str,
        query: &str,
        options: DeferredRunOptions<'_>,
        answer: impl Fn(&str) -> &'static str,
    ) -> DeferredRun {
        use crate::executor::execution::error_masking::ErrorMaskingRuntime;
        use crate::executor::projection::defer::{Hooks, Incremental, IncrementalFormat};
        let planner = PlannerSchemas::new(sdl).unwrap();
        let program = planner
            .program(&input(&parse(query), &[], true), None, |_| usize::MAX, None)
            .unwrap();
        let mut run =
            crate::executor::execution::plan::OperationRun::new(&program, planner.schema(), b"{}");
        let format = match options.legacy {
            true => IncrementalFormat::Legacy,
            false => IncrementalFormat::Spec,
        };
        let recorded = std::sync::Mutex::new(Vec::new());
        let record = |errors: &[HookError]| {
            let mut recorded = recorded.lock().unwrap();
            recorded.extend(errors.iter().map(|e| e.message.clone()));
        };
        let masking = options
            .masking
            .then(|| ErrorMaskingRuntime::compile_from_config(&Default::default()).unwrap());
        let mut parts = Incremental::new(format, program.blocks.len(), vec![]);
        parts.record = Some(&record);
        parts.masking = masking.as_ref();
        let mut hooked = Vec::new();
        let mut error = |mut e: HookError, status| {
            hooked.push(e.message.clone());
            if let Some(edit) = options.error_hook {
                edit(&mut e);
            }
            (e, status)
        };
        let mut primary = |_: &mut crate::executor::execution::plan::OperationRun<'_, '_>,
                           mut errors: Vec<HookError>,
                           members,
                           _| {
            if let Some(end) = options.end {
                end(&mut errors);
            }
            Some((errors, members, None))
        };
        let with_hooks = options.error_hook.is_some() || options.end.is_some();
        let (mut out, mut payloads) = (Vec::new(), Vec::new());
        for _ in 0..100 {
            out.clear();
            run.prepare_ready_requests(&mut out);
            for prepared in out.drain(..) {
                let body = String::from_utf8(prepared.body).unwrap();
                let request = run.request_of(prepared.ticket);
                let service = &program.requests[request as usize].sg_name;
                let extensions = format!(r#""extensions":{{"code":"BAD","service":"{service}"}}"#);
                let reply = answer(&body);
                if reply == DOWN {
                    let error = format!(r#"{{"message":"{service} is down",{extensions}}}"#);
                    run.fail_with(prepared.ticket, error.as_bytes());
                } else {
                    run.complete(prepared.ticket, bytes::Bytes::from_static(reply.as_bytes()));
                }
                let came = options
                    .errors
                    .iter()
                    .filter(|(text, _)| body.contains(text));
                for (i, (_, path)) in came.enumerate() {
                    let error = format!(r#"{{"message":"boom{i}","path":{path},{extensions}}}"#);
                    run.error(error.as_bytes());
                }
                parts.take_errors(&mut run, Some(request));
            }
            let hooks = with_hooks.then_some(Hooks {
                primary: &mut primary,
                error: &mut error,
            });
            if parts.step(&mut run, hooks, &mut payloads) {
                break;
            }
        }
        let (error_count, status) = (parts.error_count, parts.status);
        DeferredRun {
            payloads: payloads
                .into_iter()
                .map(|p| String::from_utf8(p).unwrap())
                .collect(),
            error_count,
            hooked,
            recorded: recorded.into_inner().unwrap(),
            status,
        }
    }

    /// A's users with their profiles' `pid`, B is down
    fn b_is_down(body: &str) -> &'static str {
        if is_entities(body) {
            return DOWN;
        }
        r#"{"data":{"me":{"__typename":"User","id":"1","profile":{"pid":"p1"}},"you":{"__typename":"User","id":"2","profile":{"pid":"p2"}}}}"#
    }

    const B_IS_DOWN: &str =
        r#""errors":[{"message":"b is down","extensions":{"code":"BAD","service":"b"}}]"#;

    // B's error went out with the primary part. The part with the null gets it too, and the
    // metrics and the count have it once.
    #[test]
    fn deferred_null_carries_the_error_the_primary_part_had() {
        let q = "{ me { profile { pid ... @defer { nick } } } }";
        for legacy in [false, true] {
            let options = DeferredRunOptions {
                legacy,
                ..Default::default()
            };
            let run = deferred_run(KEYLESS_PROFILE, q, options, b_is_down);
            let [first, part] = &run.payloads[..] else {
                panic!("{:#?}", run.payloads);
            };
            assert!(first.contains(B_IS_DOWN), "{first}");
            assert!(part.contains(r#""data":{"nick":null}"#), "{part}");
            assert!(part.contains(B_IS_DOWN), "{part}");
            assert_eq!(run.recorded, ["b is down"]);
            assert_eq!(run.error_count, 1);
        }
    }

    // the null fails the part: the completion notice says why, not just that it's null
    #[test]
    fn failed_part_carries_the_error_the_primary_part_had() {
        let q = "{ me { profile { pid ... @defer { bio } } } }";
        for legacy in [false, true] {
            let options = DeferredRunOptions {
                legacy,
                ..Default::default()
            };
            let run = deferred_run(KEYLESS_PROFILE, q, options, b_is_down);
            let [first, part] = &run.payloads[..] else {
                panic!("{:#?}", run.payloads);
            };
            assert!(first.contains(B_IS_DOWN), "{first}");
            assert!(part.contains(B_IS_DOWN), "{part}");
            assert!(!part.contains("Cannot return null"), "{part}");
            if !legacy {
                assert!(
                    part.contains(&format!(r#""completed":[{{"id":"0",{B_IS_DOWN}}}]"#)),
                    "{part}"
                );
            }
            assert_eq!(run.recorded, ["b is down"]);
            assert_eq!(run.error_count, 1);
        }
    }

    #[test]
    fn parts_that_share_a_failed_request_each_carry_its_error() {
        // in the primary part's request
        let q = "{ me { profile { pid ... @defer { nick } } } you { profile { pid ... @defer { nick } } } }";
        let run = deferred_run(KEYLESS_PROFILE, q, Default::default(), b_is_down);
        let all = run.payloads.join("\n");
        assert_eq!(all.matches(r#""data":{"nick":null}"#).count(), 2, "{all}");
        assert_eq!(all.matches("b is down").count(), 3, "{all}");
        assert_eq!((run.recorded.len(), run.error_count), (1, 1), "{all}");
        // in a deferred request of their own
        let q = r#"{ a: user(id:"1") { id ... @defer { name } } b: user(id:"2") { id ... @defer { name } } }"#;
        let run = deferred_run(USER_NAMES, q, Default::default(), |body| {
            if is_entities(body) {
                return DOWN;
            }
            r#"{"data":{"a":{"__typename":"User","id":"1"},"b":{"__typename":"User","id":"2"}}}"#
        });
        let all = run.payloads.join("\n");
        assert_eq!(all.matches(r#""data":{"name":null}"#).count(), 2, "{all}");
        assert_eq!(all.matches("b is down").count(), 2, "{all}");
        assert_eq!((run.recorded.len(), run.error_count), (1, 1), "{all}");
    }

    // B is down, but the part only reads what A sent, or a null A sent
    #[test]
    fn part_without_a_null_of_the_failed_request_gets_no_error() {
        let q = "{ me { profile { nick } } you { id ... @defer { profile { pid } } } }";
        let run = deferred_run(KEYLESS_PROFILE, q, Default::default(), |body| {
            if is_entities(body) && !body.contains("nick") {
                return r#"{"data":{"_entities":[{"profile":{"pid":"p2"}}]}}"#;
            }
            b_is_down(body)
        });
        let (first, rest) = run.payloads.split_first().unwrap();
        assert!(first.contains("b is down"), "{first}");
        assert!(!rest.concat().contains("errors"), "{rest:#?}");
        let q = "{ me { profile { nick } } ... @defer { you { id } } }";
        let run = deferred_run(KEYLESS_PROFILE, q, Default::default(), |body| {
            if is_entities(body) {
                return DOWN;
            }
            if body.contains("you") {
                return r#"{"data":{"you":null}}"#;
            }
            r#"{"data":{"me":{"__typename":"User","id":"1","profile":{"pid":"p"}}}}"#
        });
        let (first, rest) = run.payloads.split_first().unwrap();
        assert!(first.contains("b is down"), "{first}");
        assert!(rest.concat().contains(r#""you":null"#), "{rest:#?}");
        assert!(!rest.concat().contains("errors"), "{rest:#?}");
    }

    #[test]
    fn repeated_error_is_masked() {
        for field in ["nick", "bio"] {
            let q = format!("{{ me {{ profile {{ pid ... @defer {{ {field} }} }} }} }}");
            let options = DeferredRunOptions {
                masking: true,
                ..Default::default()
            };
            let run = deferred_run(KEYLESS_PROFILE, &q, options, b_is_down);
            let all = run.payloads.join("\n");
            assert_eq!(all.matches("Unexpected error").count(), 2, "{all}");
            assert!(!all.contains("b is down"), "{all}");
            assert_eq!(run.recorded, ["b is down"]);
        }
    }

    // the hook sees the error once, both copies are what it made of it
    #[test]
    fn repeated_error_is_what_the_hook_made_of_it() {
        for masking in [false, true] {
            for field in ["nick", "bio"] {
                let q = format!("{{ me {{ profile {{ pid ... @defer {{ {field} }} }} }} }}");
                let options = DeferredRunOptions {
                    masking,
                    error_hook: Some(|e| {
                        e.message = "try again".into();
                        // masking leaves errors with no service alone
                        e.extensions.service_name = None;
                    }),
                    ..Default::default()
                };
                let run = deferred_run(KEYLESS_PROFILE, &q, options, b_is_down);
                let all = run.payloads.join("\n");
                assert_eq!(all.matches("try again").count(), 2, "{all}");
                assert!(!all.contains("b is down"), "{all}");
                assert_eq!(run.hooked, ["b is down"]);
                assert_eq!(run.error_count, 1);
                assert_eq!(run.status, http::StatusCode::OK);
            }
        }
    }

    // the end hooks can change the list: a changed error is repeated as changed, one they
    // dropped isn't
    #[test]
    fn repeated_error_follows_the_end_hooks() {
        let q = "{ me { profile { pid ... @defer { nick } } } }";
        let with_end = |end| {
            let options = DeferredRunOptions {
                end: Some(end),
                ..Default::default()
            };
            deferred_run(KEYLESS_PROFILE, q, options, b_is_down)
        };
        let run = with_end(|errors| {
            errors[0].message = "changed".into();
            errors.push(HookError::from("added"));
        });
        assert!(run.payloads[0].contains("added"), "{:#?}", run.payloads);
        assert!(run.payloads[1].contains("changed"), "{:#?}", run.payloads);
        assert!(!run.payloads[1].contains("added"), "{:#?}", run.payloads);
        let run = with_end(|errors| errors.insert(0, HookError::from("added")));
        assert!(run.payloads[1].contains("b is down"), "{:#?}", run.payloads);
        assert!(!run.payloads[1].contains("added"), "{:#?}", run.payloads);
        let run = with_end(|errors| errors.clear());
        assert!(
            !run.payloads.concat().contains("errors"),
            "{:#?}",
            run.payloads
        );
    }

    // errors of single items: each part gets the one above its own null
    #[test]
    fn repeated_error_is_the_one_of_the_same_item() {
        let q = "{ users { profile { pid ... @defer { nick } } } }";
        let options = DeferredRunOptions {
            errors: &[
                ("_entities", r#"["users",0,"profile"]"#),
                ("_entities", r#"["users",2,"profile"]"#),
            ],
            ..Default::default()
        };
        let run = deferred_run(KEYLESS_PROFILE, q, options, |body| {
            if is_entities(body) {
                return r#"{"data":{"_entities":[{"profile":null},{"profile":{"nick":null}},{"profile":null}]}}"#;
            }
            r#"{"data":{"users":[{"__typename":"User","id":"1","profile":{"pid":"p1"}},{"__typename":"User","id":"2","profile":{"pid":"p2"}},{"__typename":"User","id":"3","profile":{"pid":"p3"}}]}}"#
        });
        let part = run.payloads.last().unwrap();
        for (id, error) in [
            ("0", Some(("boom0", 0))),
            ("1", None),
            ("2", Some(("boom1", 2))),
        ] {
            let at = format!(r#"{{"id":"{id}","data":{{"nick":null}}"#);
            let after = part.split(&at).nth(1).unwrap();
            let Some((message, i)) = error else {
                assert!(after.starts_with('}'), "{part}");
                continue;
            };
            let want =
                format!(r#","errors":[{{"message":"{message}","path":["users",{i},"profile"]"#);
            assert!(after.starts_with(&want), "{part}");
        }
        assert_eq!(run.error_count, 2);
    }

    // two requests failed: a part's null gets the error of the one that has its field
    #[test]
    fn repeated_error_is_from_the_request_with_the_field() {
        let sdl = KEYLESS_PROFILE
            .replace(
                r#"B @join__graph(name: "b", url: "")"#,
                r#"B @join__graph(name: "b", url: "") C @join__graph(name: "c", url: "")"#,
            )
            .replace(
                r#"type User @join__type(graph: A, key: "id")"#,
                r#"type User @join__type(graph: C, key: "id") @join__type(graph: A, key: "id")"#,
            )
            .replace(
                "id: ID!\n",
                "id: ID!\n  city: String @join__field(graph: C)\n",
            );
        let q = "{ me { city profile { pid ... @defer { nick } } } }";
        let run = deferred_run(&sdl, q, Default::default(), b_is_down);
        let first = &run.payloads[0];
        assert!(
            first.contains("b is down") && first.contains("c is down"),
            "{first}"
        );
        let part = run.payloads.last().unwrap();
        assert!(
            part.contains("b is down") && !part.contains("c is down"),
            "{part}"
        );
    }

    // C has the key B needs. C is down, so B is never asked: the null is C's
    #[test]
    fn null_of_a_request_that_never_went_out_carries_the_error_that_stopped_it() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
}
type Query @join__type(graph: A) { me: User you: User }
type User @join__type(graph: A, key: "id") @join__type(graph: C, key: "id") @join__type(graph: B, key: "sku") {
  id: ID! @join__field(graph: A) @join__field(graph: C)
  sku: ID @join__field(graph: C) @join__field(graph: B)
  nick: String @join__field(graph: B)
}
"#;
        let q = "{ me { id ... @defer { nick } } you { id ... @defer { nick } } }";
        let run = deferred_run(SDL, q, Default::default(), |body| {
            assert!(!body.contains("nick"), "{body}");
            b_is_down(body)
        });
        let all = run.payloads.join("\n");
        assert_eq!(all.matches(r#""data":{"nick":null}"#).count(), 2, "{all}");
        assert_eq!(all.matches("c is down").count(), 2, "{all}");
        assert_eq!((run.recorded.len(), run.error_count), (1, 1), "{all}");
    }

    // 32x the items, each with a null and an error to repeat, takes nowhere near 1024x the time
    #[test]
    fn repeated_errors_take_linear_time() {
        let q = "{ users { profile { pid ... @defer { nick } } } }";
        let time = |n: usize| {
            let users: Vec<String> = (0..n)
                .map(|i| format!(r#"{{"__typename":"User","id":"{i}","profile":{{"pid":"p"}}}}"#))
                .collect();
            let reply = format!(r#"{{"data":{{"users":[{}]}}}}"#, users.join(","));
            let reply: &'static str = Box::leak(reply.into_boxed_str());
            let start = std::time::Instant::now();
            let run = deferred_run(KEYLESS_PROFILE, q, Default::default(), |body| {
                if is_entities(body) {
                    return DOWN;
                }
                reply
            });
            let took = start.elapsed();
            let sent = run.payloads.concat().matches("b is down").count();
            assert_eq!(sent, n + 1);
            took
        };
        let small = (0..3).map(|_| time(1_000)).min().unwrap();
        let large = (0..3).map(|_| time(32_000)).min().unwrap();
        assert!(
            large < small * 100,
            "32x the items took {large:?} vs {small:?}"
        );
    }

    // one deferred fragment under a list: each item's part is announced without looking
    // through the other items' ones, so 32x the items takes nowhere near 1024x the time
    #[test]
    fn deferred_list_announces_in_linear_time() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { users: [User] @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  name: String @join__field(graph: B)
}
"#;
        let time = |n: usize| {
            let users: Vec<String> = (0..n)
                .map(|i| format!(r#"{{"__typename":"User","id":"{i}"}}"#))
                .collect();
            let reply = format!(r#"{{"data":{{"users":[{}]}}}}"#, users.join(","));
            let reply: &'static str = Box::leak(reply.into_boxed_str());
            let start = std::time::Instant::now();
            let (all, _) = run_deferred(SDL, "{ users { id ... @defer { name } } }", b"{}", |b| {
                if b.contains("_entities") {
                    r#"{"data":{"_entities":[]}}"#
                } else {
                    reply
                }
            });
            assert!(all.contains("pending"), "{}", &all[..200.min(all.len())]);
            start.elapsed()
        };
        let small = (0..3).map(|_| time(1_000)).min().unwrap();
        let large = (0..3).map(|_| time(32_000)).min().unwrap();
        assert!(
            large < small * 100,
            "32x the items took {large:?} vs {small:?}"
        );
    }

    // a deferred null on a field another part already delivered (or delivers in the same
    // payload) fails the fragment, the delivered value stays
    #[test]
    fn deferred_null_keeps_a_field_another_part_delivered() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
}
type Query @join__type(graph: A) { user: User @join__field(graph: A) }
type User @join__type(graph: A, key: "id") {
  id: ID!
  profile: Profile
}
type Profile @join__type(graph: A) {
  a: String
  b: String!
}
"#;
        for q in [
            "query($show: Boolean!) { user { id ... @defer { profile { b } } profile @include(if: $show) { a } } }",
            r#"{ user { id ... @defer(label: "d1") { profile { a } } ... @defer(label: "d2") { profile { b } } } }"#,
        ] {
            let (all, sent) = run_deferred(SDL, q, br#"{"show":true}"#, |body| {
                if body.contains("_entities") {
                    r#"{"data":{"_entities":[{"__typename":"User","id":"1","profile":{"a":"A","b":null}}]}}"#
                } else {
                    r#"{"data":{"user":{"__typename":"User","id":"1","profile":{"a":"A","b":null}}}}"#
                }
            });
            assert!(all.contains(r#""profile":{"a":"A"}"#), "{q}\n{all}\n{sent:#?}");
            assert!(!all.contains(r#""profile":null"#), "{q}\n{all}\n{sent:#?}");
            assert!(all.contains("Cannot return null"), "{q}\n{all}\n{sent:#?}");
        }
    }

    // a copy of the parent with its own `@include` isn't where the deferred list goes: off,
    // it isn't there at all and the reviews would be lost
    #[test]
    fn deferred_list_skips_a_conditional_copy_of_the_parent() {
        let q = "query($show: Boolean!) { me { profile @include(if: $show) { reviews { id } } ...F } } fragment F on User { profile { id ... @defer { reviews { body } } } }";
        let (all, sent) = run_deferred(DEFER_LISTS, q, br#"{"show":false}"#, |body| {
            if body.contains("...on Profile") {
                r#"{"data":{"_entities":[{"reviews":[{"body":"b1"}]}]}}"#
            } else if body.contains("...on Review") {
                r#"{"data":{"_entities":[{"body":"b1"}]}}"#
            } else {
                r#"{"data":{"me":{"profile":{"id":"p1","__typename":"Profile"}}}}"#
            }
        });
        assert!(
            all.contains(r#""reviews":[{"body":"b1"}]"#),
            "{all}\n{sent:#?}"
        );
    }

    // a list with `@requires` is still one list: its deferred children come by key
    #[test]
    fn deferred_children_of_a_required_list_read_it_once() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { me: User @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  region: String @join__field(graph: A) @join__field(graph: B, external: true)
  reviews: [Review] @join__field(graph: B, requires: "region")
}
type Review @join__type(graph: B, key: "id") {
  id: ID!
  body: String @join__field(graph: B)
}
"#;
        let q = "{ me { id reviews { id } ... @defer { reviews { body } } } }";
        let texts = request_texts(SDL, q);
        let reads = texts.iter().filter(|t| t.contains("reviews")).count();
        assert_eq!(reads, 1, "{texts:#?}");
        assert!(
            texts.iter().any(|t| t.contains("...on Review")),
            "{texts:#?}"
        );
    }

    // an escaped char or a comment in a string argument is still the same argument: the
    // deferred copy reads the primary part's list
    #[test]
    fn deferred_root_field_with_escapes_or_comments_reads_once() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { products(tag: String): [Product] @join__field(graph: A) }
type Product @join__type(graph: A, key: "upc") @join__type(graph: B, key: "upc") {
  upc: ID!
  name: String @join__field(graph: B)
}
"#;
        for q in [
            r#"{ products(tag:"A") { upc } ... @defer { products(tag:"A") { name } } }"#,
            "{ products(tag:\"A\") { upc } ... @defer { products(tag: # c\n \"A\") { name } } }",
            r#"{ products(tag:"A") { upc } ... @defer { products(tag:"""A""") { name } } }"#,
        ] {
            let texts = request_texts(SDL, q);
            let reads: usize = texts.iter().map(|t| t.matches("products").count()).sum();
            assert_eq!(reads, 1, "{q}\n{texts:#?}");
        }
    }

    const ORDER_REQUIRES: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { orders: [Order] @join__field(graph: A) }
type Order @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  price(c: String, tags: [String]): Int @join__field(graph: A) @join__field(graph: B, external: true)
  first: Int @join__field(graph: B, requires: "FIRST")
  second: Int @join__field(graph: B, requires: "SECOND")
}
"#;

    /// `ORDER_REQUIRES` with `first` and `second` requiring these field sets (SDL-escaped)
    fn order_requires(first: &str, second: &str) -> String {
        ORDER_REQUIRES
            .replace("FIRST", first)
            .replace("SECOND", second)
    }

    // a fragment on the requiring type is flattened into the representation: its price with
    // other arguments clashes like a plain one
    #[test]
    fn same_type_fragment_in_requires_clashes() {
        let sdl = order_requires(
            r#"price(c: \"USD\")"#,
            r#"... on Order { price(c: \"EUR\") }"#,
        );
        let texts = request_texts(&sdl, "{ orders { first second } }");
        // batched into one request: each fetch is its own `_entities`
        let entities: usize = texts.iter().map(|t| t.matches("_entities(").count()).sum();
        assert_eq!(entities, 2, "{texts:#?}");
    }

    // three empty strings aren't one empty block string: two prices
    #[test]
    fn empty_strings_in_requires_stay_apart() {
        let sdl = order_requires(
            r#"price(tags: [\"\", \"\", \"\"])"#,
            r#"price(tags: [\"\"\"\"\"\"])"#,
        );
        let texts = request_texts(&sdl, "{ orders { first second } }");
        assert_eq!(texts[0].matches("price(").count(), 2, "{texts:#?}");
    }

    // these two arguments hash to the same alias: the second one gets another
    #[test]
    fn requires_aliases_with_the_same_hash_stay_apart() {
        let sdl = order_requires("price(n: 211397705)", "price(n: 427792299)")
            .replace("tags: [String]", "tags: [String], n: Int");
        let texts = request_texts(&sdl, "{ orders { first second } }");
        let text = &texts[0];
        let aliases: std::collections::HashSet<&str> = text
            .match_indices("price_")
            .map(|(i, _)| &text[i..i + 14])
            .collect();
        assert_eq!(aliases.len(), 2, "{texts:#?}");
    }

    /// How many requests read `field`
    fn reads(texts: &[String], field: &str) -> usize {
        texts.iter().filter(|t| t.contains(field)).count()
    }

    // a required field's own requirement is in the parent subgraph: it still goes in the
    // representation, `net` needs `base`
    #[test]
    fn nested_requirement_owned_by_the_parent_is_selected() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
}
type Query @join__type(graph: A) { order: Order @join__field(graph: A) }
type Order @join__type(graph: A, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  item: Item @join__field(graph: A) @join__field(graph: C, external: true)
  total: Float @join__field(graph: C, requires: "item { net }")
}
type Item @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  base: Float @join__field(graph: A) @join__field(graph: B, external: true)
  net: Float @join__field(graph: B, requires: "base") @join__field(graph: C, external: true)
}
"#;
        let texts = request_texts(SDL, "{ order { total } }");
        assert!(texts[0].contains("base"), "{texts:#?}");
    }

    // two nested required fields that need `price` with other arguments: one representation
    // each, like at the top
    #[test]
    fn nested_requirements_with_other_arguments_stay_apart() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
  D @join__graph(name: "d", url: "")
}
type Query @join__type(graph: A) { order: Order @join__field(graph: A) }
type Order @join__type(graph: A, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  item: Item @join__field(graph: A) @join__field(graph: C, external: true)
  total: Float @join__field(graph: C, requires: "item { usd eur }")
}
type Item @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") @join__type(graph: D, key: "id") {
  id: ID!
  price(c: String): Float @join__field(graph: D) @join__field(graph: B, external: true)
  usd: Float @join__field(graph: B, requires: "price(c: \"USD\")") @join__field(graph: C, external: true)
  eur: Float @join__field(graph: B, requires: "price(c: \"EUR\")") @join__field(graph: C, external: true)
}
"#;
        let texts = request_texts(SDL, "{ order { total } }");
        let b = texts.iter().find(|t| t.contains("usd")).unwrap();
        assert!(b.contains("_e1:"), "{texts:#?}");
    }

    // a fragment on the requiring type in `@requires`: the child it needs from another
    // subgraph is still fetched first
    #[test]
    fn same_type_fragment_in_requires_fetches_its_child() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
}
type Query @join__type(graph: A) { order: Order @join__field(graph: A) }
type Order @join__type(graph: A, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  item: Item @join__field(graph: A) @join__field(graph: C, external: true)
  total: Float @join__field(graph: C, requires: "... on Order { item { id price } }")
}
type Item @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  price: Float @join__field(graph: B) @join__field(graph: C, external: true)
}
"#;
        let texts = request_texts(SDL, "{ order { total } }");
        assert!(
            texts.iter().any(|t| t.contains("...on Item{price}")),
            "{texts:#?}"
        );
    }

    const FRIEND_REVIEWS: &str = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { me: User }
type User @join__type(graph: A, key: "id") { id: ID! reviews: [Review] friend: User }
type Review @join__type(graph: A, key: "id") { id: ID! body: String }
"#;

    // the deferred list belongs to the friend: the one on `me` isn't it
    #[test]
    fn deferred_list_isnt_an_ancestors_list() {
        let q = "{ me { reviews { id } friend { id ... @defer { reviews { body } } } } }";
        let texts = request_texts(FRIEND_REVIEWS, q);
        assert!(
            texts
                .iter()
                .any(|t| t.contains("...on User{reviews{body}}")),
            "{texts:#?}"
        );
    }

    // the friend's own list is found from the piece `me` is planned with
    #[test]
    fn deferred_list_finds_its_owner_below_a_piece() {
        let q = "{ me { friend { id reviews { id } ... @defer { reviews { body } } } } }";
        let texts = request_texts(FRIEND_REVIEWS, q);
        assert_eq!(reads(&texts, "reviews"), 1, "{texts:#?}");
        assert!(
            texts.iter().any(|t| t.contains("...on Review{body}")),
            "{texts:#?}"
        );
    }

    // items with no key: the deferred `body` comes with the primary part's list
    #[test]
    fn deferred_children_of_an_unkeyed_list_read_it_once() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { me: User }
type User @join__type(graph: A, key: "id") { id: ID! reviews: [Review] }
type Review @join__type(graph: A) { id: ID! body: String }
"#;
        let q = "{ me { id reviews { id } ... @defer { reviews { body } } } }";
        let texts = request_texts(SDL, q);
        assert_eq!(texts.len(), 1, "{texts:#?}");
        assert!(texts[0].contains("reviews{id body}"), "{texts:#?}");
    }

    // the owner of `reviews` keys users by `handle`, from another subgraph: the deferred
    // copy still reads the primary part's list
    #[test]
    fn deferred_list_behind_a_hop_key_reads_it_once() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
}
type Query @join__type(graph: A) { me: User @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: C, key: "handle") {
  id: ID! @join__field(graph: A) @join__field(graph: B)
  handle: String @join__field(graph: B) @join__field(graph: C)
  reviews: [Review] @join__field(graph: C)
}
type Review @join__type(graph: C, key: "id") { id: ID! body: String }
"#;
        let q = "{ me { id reviews { id } ... @defer { reviews { body } } } }";
        let texts = request_texts(SDL, q);
        assert_eq!(reads(&texts, "reviews"), 1, "{texts:#?}");
    }

    // the root list's owner keys users by `handle`, which only another subgraph has: the
    // deferred copy still reads the primary part's list
    #[test]
    fn deferred_root_list_behind_a_hop_key_reads_it_once() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
}
type Query @join__type(graph: A) { users: [User] @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: C, key: "handle") {
  id: ID! @join__field(graph: A) @join__field(graph: B)
  handle: String @join__field(graph: B) @join__field(graph: C)
  rating: Int @join__field(graph: C)
}
"#;
        let q = "{ users { id } ... @defer { users { rating } } }";
        let texts = request_texts(SDL, q);
        assert_eq!(reads(&texts, "users"), 1, "{texts:#?}");
        assert!(texts.iter().any(|t| t.contains("rating")), "{texts:#?}");
    }

    // a directive only the router knows (`@audit`) doesn't make the deferred copy of a root
    // list another field: it's read once
    #[test]
    fn deferred_root_list_with_a_router_directive_reads_it_once() {
        const SDL: &str = r#"
schema { query: Query }
directive @audit on FIELD
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { products: [Product] }
type Product @join__type(graph: A, key: "id") { id: ID! name: String }
"#;
        let q = "{ products @audit { id } ... @defer { products { name } } }";
        let texts = request_texts(SDL, q);
        assert_eq!(reads(&texts, "products"), 1, "{texts:#?}");
        assert!(texts.iter().all(|t| !t.contains("audit")), "{texts:#?}");
    }

    // same with a guard that always passes next to it: `@include(if: true)` is no guard
    #[test]
    fn deferred_root_list_with_a_router_directive_and_a_constant_guard_reads_it_once() {
        const SDL: &str = r#"
schema { query: Query }
directive @audit on FIELD
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { products: [Product] }
type Product @join__type(graph: A, key: "id") { id: ID! name: String }
"#;
        for q in [
            "{ products @audit @include(if: true) { id } ... @defer { products { name } } }",
            "{ products @audit @skip(if: false) { id } ... @defer { products { name } } }",
        ] {
            let texts = request_texts(SDL, q);
            assert_eq!(reads(&texts, "products"), 1, "{q}: {texts:#?}");
            assert!(texts.iter().any(|t| t.contains("name")), "{q}: {texts:#?}");
        }
    }

    // a router-only directive on an entity field: the deferred copy of `name` is still the
    // field the primary fetches, no second entity request
    #[test]
    fn deferred_entity_field_with_a_router_directive_is_fetched_once() {
        const SDL: &str = r#"
schema { query: Query }
directive @audit(tag: String) on FIELD | INLINE_FRAGMENT
enum join__Graph { A @join__graph(name: "a", url: "") B @join__graph(name: "b", url: "") }
type Query @join__type(graph: A) { me: User @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  name: String @join__field(graph: B)
}
"#;
        let q = r#"{ me { name @audit(tag: "x") } ... @defer { me { name } } }"#;
        let texts = request_texts(SDL, q);
        assert_eq!(texts.len(), 2, "{texts:#?}");
    }

    // `... @defer @audit` is a plain `@defer`: no condition to plan around, `users` is read
    // once
    #[test]
    fn defer_with_a_router_directive_next_to_it_is_a_plain_defer() {
        const SDL: &str = r#"
schema { query: Query }
directive @audit on FIELD | INLINE_FRAGMENT
enum join__Graph { A @join__graph(name: "a", url: "") B @join__graph(name: "b", url: "") }
type Query @join__type(graph: A) { users: [User] @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  name: String @join__field(graph: B)
}
"#;
        let q = "{ users { name } ... @defer @audit { users { name } } ... @defer { users { name @audit } } }";
        let texts = request_texts(SDL, q);
        assert_eq!(reads(&texts, "users"), 1, "{texts:#?}");
        assert_eq!(texts.len(), 2, "{texts:#?}");
    }

    // `Label` has no key, but B gets `Store.label` by the store's `id`: the deferred
    // `label { code }` goes there from the primary part's list, no second `stores`
    #[test]
    fn deferred_root_list_with_a_keyless_child_from_another_subgraph_reads_it_once() {
        let sdl = include_str!("../../../fixture/tests/defer-gaps.supergraph.graphql");
        let texts = request_texts(
            sdl,
            "{ stores { id } ... @defer { stores { label { code } } } }",
        );
        assert_eq!(reads(&texts, "stores"), 1, "{texts:#?}");
        assert!(texts.iter().any(|t| t.contains("code")), "{texts:#?}");
    }

    // a `@requires` field the primary part fetches, written again in a deferred fragment next
    // to other work: the deferred copy is the same value, no second call for it
    #[test]
    fn repeated_required_field_in_a_deferred_fragment_is_fetched_once() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
}
type Query @join__type(graph: A) { me: User @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  tier: String @join__field(graph: A) @join__field(graph: B, external: true)
  credit: Int @join__field(graph: B, requires: "tier")
  bio: String @join__field(graph: C)
}
"#;
        let q = "{ me { credit ... @defer { credit bio } } }";
        let texts = request_texts(SDL, q);
        assert_eq!(reads(&texts, "credit"), 1, "{texts:#?}");
        assert!(texts.iter().any(|t| t.contains("bio")), "{texts:#?}");
    }

    // an interface object's `@requires` list deferred for Admins, read for Guests outside the
    // `... @defer`: the Admins still go to the subgraph
    #[test]
    fn deferred_required_list_of_an_interface_object_keeps_each_type() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { accounts: [Account] @join__field(graph: A) }
interface Account @join__type(graph: A, key: "id") @join__type(graph: B, key: "id", isInterfaceObject: true) {
  id: ID!
  tier: String @join__field(graph: A) @join__field(graph: B, external: true)
  items: [Item] @join__field(graph: B, requires: "tier")
}
type Admin implements Account @join__implements(graph: A, interface: "Account") @join__type(graph: A, key: "id") {
  id: ID!
  tier: String
  items: [Item] @join__field
}
type Guest implements Account @join__implements(graph: A, interface: "Account") @join__type(graph: A, key: "id") {
  id: ID!
  tier: String
  items: [Item] @join__field
}
type Item @join__type(graph: B, key: "id") { id: ID! price: Int }
"#;
        let q = "{ accounts { id ... on Guest { items { id } } ... on Admin @defer { items { price } } } }";
        let (all, sent) = run_deferred(SDL, q, b"{}", |body| {
            if body.contains("accounts") {
                return r#"{"data":{"accounts":[{"__typename":"Guest","id":"g1","tier":"t1"},{"__typename":"Admin","id":"a1","tier":"t2"}]}}"#;
            }
            match (body.find(r#""g1""#), body.find(r#""a1""#)) {
                (Some(g), Some(a)) if g < a => {
                    r#"{"data":{"_entities":[{"items":[{"__typename":"Item","id":"i1","price":1}]},{"items":[{"__typename":"Item","id":"i2","price":2}]}]}}"#
                }
                (Some(_), Some(_)) => {
                    r#"{"data":{"_entities":[{"items":[{"__typename":"Item","id":"i2","price":2}]},{"items":[{"__typename":"Item","id":"i1","price":1}]}]}}"#
                }
                (Some(_), None) => {
                    r#"{"data":{"_entities":[{"items":[{"__typename":"Item","id":"i1","price":1}]}]}}"#
                }
                _ => {
                    r#"{"data":{"_entities":[{"items":[{"__typename":"Item","id":"i2","price":2}]}]}}"#
                }
            }
        });
        assert!(
            sent.iter()
                .any(|b| b.contains("_entities") && b.contains(r#""a1""#)),
            "{sent:#?}"
        );
        assert!(all.contains(r#""items":[{"price":2}]"#), "{all}\n{sent:#?}");
        assert!(all.contains(r#""items":[{"id":"i1"}]"#), "{all}\n{sent:#?}");
    }

    // a deferred entity field under one union member next to the same field under another
    // member: the entity fetch they share takes items from both
    #[test]
    fn deferred_entity_field_shared_across_union_members_takes_both() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { results: [Result] @join__field(graph: A) }
union Result @join__type(graph: A) @join__unionMember(graph: A, member: "Left") @join__unionMember(graph: A, member: "Right") = Left | Right
type Left @join__type(graph: A) { item: Item }
type Right @join__type(graph: A) { item: Item }
type Item @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  price: Int @join__field(graph: B)
}
"#;
        let q = "{ results { ... on Left { item { id price } } ... on Right { item { id ... @defer { price } } } } }";
        let (all, sent) = run_deferred(SDL, q, b"{}", |body| {
            if body.contains("results") {
                return r#"{"data":{"results":[{"__typename":"Left","item":{"__typename":"Item","id":"1"}},{"__typename":"Right","item":{"__typename":"Item","id":"2"}}]}}"#;
            }
            match (body.find(r#""1""#), body.find(r#""2""#)) {
                (Some(a), Some(b)) if a < b => {
                    r#"{"data":{"_entities":[{"price":10},{"price":20}]}}"#
                }
                (Some(_), Some(_)) => r#"{"data":{"_entities":[{"price":20},{"price":10}]}}"#,
                (Some(_), None) => r#"{"data":{"_entities":[{"price":10}]}}"#,
                _ => r#"{"data":{"_entities":[{"price":20}]}}"#,
            }
        });
        // one call for both items, the deferred one goes in the primary's
        assert_eq!(sent.len(), 2, "{sent:#?}");
        assert!(all.contains(r#""price":10"#), "{all}\n{sent:#?}");
        assert!(all.contains(r#""price":20"#), "{all}\n{sent:#?}");
    }

    // sibling defers, the list waits on `region` from a third subgraph: the second one still
    // reads the first one's list
    #[test]
    fn sibling_defers_share_a_list_with_a_third_party_requirement() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
}
type Query @join__type(graph: A) { me: User @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  region: String @join__field(graph: C) @join__field(graph: B, external: true)
  reviews: [Review] @join__field(graph: B, requires: "region")
}
type Review @join__type(graph: B, key: "id") {
  id: ID!
  body: String @join__field(graph: B)
}
"#;
        let q = "{ me { id ... @defer { reviews { id } } ... @defer { reviews { body } } } }";
        let texts = request_texts(SDL, q);
        assert_eq!(reads(&texts, "reviews"), 1, "{texts:#?}");
    }

    // an interface object interface nothing implements: a fragment on it still writes its
    // fields
    #[test]
    fn lone_interface_object_keeps_fragments_on_it() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { node: Node @join__field(graph: A) }
interface Node @join__type(graph: A, key: "id", isInterfaceObject: true) @join__type(graph: B, key: "id") {
  id: ID!
  name: String @join__field(graph: A)
}
"#;
        for q in [
            "{ node { ... on Node { id name } } }",
            "{ node { ...F } } fragment F on Node { id name }",
        ] {
            let (response, sent) = run_with(
                SDL,
                q,
                |_| r#"{"data":{"node":{"__typename":"Node","id":"1","name":"N"}}}"#,
            );
            assert_eq!(
                response, r#"{"data":{"node":{"id":"1","name":"N"}}}"#,
                "{q}\n{sent:#?}"
            );
        }
    }

    // a field whose type differs between implementations (`String!` on one, `String` on the
    // other), on an object only known as the interface: written with the interface's own
    // definition
    #[test]
    fn covariant_field_on_an_object_known_only_as_the_interface() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { item: Item @join__field(graph: A) }
interface Item @join__type(graph: A, key: "id", isInterfaceObject: true) @join__type(graph: B, key: "id") {
  id: ID!
  label: String @join__field(graph: B)
}
type Book implements Item @join__implements(graph: B, interface: "Item") @join__type(graph: B, key: "id") { id: ID! label: String! }
type Movie implements Item @join__implements(graph: B, interface: "Item") @join__type(graph: B, key: "id") { id: ID! label: String }
"#;
        let (response, sent) = run_with(SDL, "{ item { label } }", |body| {
            if body.contains("_entities") {
                r#"{"data":{"_entities":[{"label":"Hello"}]}}"#
            } else {
                r#"{"data":{"item":{"__typename":"Item","id":"1"}}}"#
            }
        });
        assert_eq!(
            response, r#"{"data":{"item":{"label":"Hello"}}}"#,
            "{sent:#?}"
        );
        // more than 64 places of one key: the same through the wide masks
        let q = format!("{{ item {{ {} }} }}", "label ".repeat(70));
        let (response, sent) = run_with(SDL, &q, |body| {
            if body.contains("_entities") {
                r#"{"data":{"_entities":[{"label":"Hello"}]}}"#
            } else {
                r#"{"data":{"item":{"__typename":"Item","id":"1"}}}"#
            }
        });
        assert_eq!(
            response, r#"{"data":{"item":{"label":"Hello"}}}"#,
            "{sent:#?}"
        );
    }

    // a non-null @fromContext argument on an interface object: the entity call keeps its
    // `... on Item` part, there's no per-type split for a subgraph that only knows the
    // interface
    #[test]
    fn non_null_context_argument_on_an_interface_object() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { user: User @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @context(name: "u") {
  id: ID!
  currency: String @join__field(graph: A)
  items: [Item] @join__field(graph: A)
}
interface Item @join__type(graph: A, key: "id") @join__type(graph: B, key: "id", isInterfaceObject: true) {
  id: ID!
  price: Int @join__field(graph: B, contextArguments: [{context: "u", name: "cur", type: "String!", selection: "{ currency }"}])
}
type Book implements Item @join__implements(graph: A, interface: "Item") @join__type(graph: A, key: "id") {
  id: ID!
  price: Int @join__field(graph: B, contextArguments: [{context: "u", name: "cur", type: "String!", selection: "{ currency }"}])
}
type Movie implements Item @join__implements(graph: A, interface: "Item") @join__type(graph: A, key: "id") {
  id: ID!
  price: Int @join__field(graph: B, contextArguments: [{context: "u", name: "cur", type: "String!", selection: "{ currency }"}])
}
"#;
        let (response, sent) = run_with(SDL, "{ user { items { id price } } }", |body| {
            if body.contains("_entities") {
                r#"{"data":{"_entities":[{"price":1},{"price":2}]}}"#
            } else {
                r#"{"data":{"user":{"__typename":"User","id":"u","currency":"USD","items":[{"__typename":"Book","id":"1"},{"__typename":"Movie","id":"2"}]}}}"#
            }
        });
        let entities: Vec<&String> = sent.iter().filter(|b| b.contains("_entities")).collect();
        assert!(!entities.is_empty(), "{sent:#?}");
        for body in &entities {
            assert!(body.contains("...on Item{price(cur:"), "{sent:#?}");
        }
        assert!(
            response.contains(r#""price":1"#) && response.contains(r#""price":2"#),
            "{response}\n{sent:#?}"
        );
    }

    // two aliases share a @fromContext variable, one of them is null: the variable goes out
    // once, with the other one's value
    #[test]
    fn context_variable_shared_by_aliases_goes_out_once() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { user: User @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @context(name: "u") {
  id: ID!
  currency: String! @join__field(graph: A)
  a: Item @join__field(graph: A)
  b: Item @join__field(graph: A)
}
type Item @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  price: Int @join__field(graph: B, contextArguments: [{context: "u", name: "cur", type: "String", selection: "{ currency }"}])
  extra: String @join__field(graph: B)
}
"#;
        for q in [
            "{ user { a { id price extra } b { id price } } }",
            "{ user { a { id price } b { id price extra } } }",
        ] {
            let (_, sent) = run_with(SDL, q, |body| {
                if body.contains("_entities") {
                    r#"{"data":{"_entities":[{"price":1}]}}"#
                } else {
                    r#"{"data":{"user":{"__typename":"User","id":"u","currency":"USD","a":null,"b":{"__typename":"Item","id":"2"}}}}"#
                }
            });
            let entities: Vec<&String> = sent.iter().filter(|b| b.contains("_entities")).collect();
            assert!(!entities.is_empty(), "{q}\n{sent:#?}");
            for body in entities {
                // a repeated key would be last-wins here, so count them in the text too
                let v: serde_json::Value = serde_json::from_str(body).unwrap();
                for (k, value) in v["variables"].as_object().unwrap() {
                    if k.starts_with("__context") {
                        assert_eq!(value, "USD", "{q}\n{body}");
                        assert_eq!(body.matches(&format!("\"{k}\":")).count(), 1, "{q}\n{body}");
                    }
                }
            }
        }
    }

    // the same @fromContext field one and two levels below the context: each copy gets its own
    // variable, so each user's price goes out with that user's currency
    #[test]
    fn context_copies_at_different_depths_get_their_own_values() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { users: [User] @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @context(name: "u") {
  id: ID!
  currency: String! @join__field(graph: A)
  a: Item @join__field(graph: A)
  b: Box @join__field(graph: A)
}
type Box @join__type(graph: A) { c: Item @join__field(graph: A) }
type Item @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  price: Int @join__field(graph: B, contextArguments: [{context: "u", name: "cur", type: "String!", selection: "{ currency }"}])
  extra: String @join__field(graph: B)
}
"#;
        let (_, sent) = run_with(
            SDL,
            "{ users { a { price } b { c { price extra } } } }",
            |body| {
                if body.contains("_entities") {
                    r#"{"data":{"_entities":[{"price":1,"extra":"x"}]}}"#
                } else {
                    r#"{"data":{"users":[{"__typename":"User","id":"u1","currency":"USD","a":{"__typename":"Item","id":"1"},"b":null},{"__typename":"User","id":"u2","currency":"EUR","a":null,"b":{"c":{"__typename":"Item","id":"2"}}}]}}"#
                }
            },
        );
        let mut values = Vec::new();
        for body in sent.iter().filter(|b| b.contains("_entities")) {
            let v: serde_json::Value = serde_json::from_str(body).unwrap();
            for (k, value) in v["variables"].as_object().unwrap() {
                if k.starts_with("__context") {
                    values.push(value.as_str().unwrap().to_string());
                }
            }
        }
        values.sort();
        assert_eq!(values, ["EUR", "USD"], "{sent:#?}");
    }

    #[test]
    fn context_names_skip_client_variables() {
        let sdl = include_str!("../../../fixture/tests/context-with-directives.supergraph.graphql");
        let requests = request_texts(
            sdl,
            "query Q($__context_0: Boolean!) { plan { discount @include(if: $__context_0) } }",
        );
        assert!(
            requests
                .iter()
                .any(|text| text.contains("tier:$__context_1")),
            "{requests:#?}"
        );
    }

    // the client takes the response key of a required contextual field: the aliased copy the
    // requirement fetches still gets its @fromContext argument
    #[test]
    fn aliased_required_field_keeps_its_context_argument() {
        let path = "fixture/tests/context-with-directives.supergraph.graphql";
        let sdl = std::fs::read_to_string(path).unwrap().replace(
            "  value: Int @join__field(graph: A, contextArguments",
            "  other: String @join__field(graph: A)\n  value: Int @join__field(graph: A, contextArguments",
        );
        let texts = request_texts(&sdl, "{ plan { discount offer { value: other } } }");
        let text = texts
            .iter()
            .find(|t| t.contains("_entities") && t.contains(":value"))
            .unwrap_or_else(|| panic!("{texts:#?}"));
        assert!(
            text.contains(":value(tier:$__context_0)") && text.contains("$__context_0:String"),
            "{text}"
        );
    }

    /// `request_texts` with `experimental_abstract_type_folding` on or off
    fn request_texts_folded(sdl: &str, query: &str, fold: bool) -> Vec<String> {
        let planner = PlannerSchemas::new(sdl)
            .unwrap()
            .with_abstract_type_folding(fold);
        let op = super::op::parse(query, planner.schema()).unwrap();
        let p = super::plan::plan(planner.schema(), &op);
        super::print::requests(&p)
            .into_iter()
            .map(|r| r.text)
            .collect()
    }

    // `val` is `Int!` on A and `Int` on B: next to each other one of them needs an alias
    const VAL_APART: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { items: [Item!]! @join__field(graph: A) }
union Item @join__type(graph: A) @join__unionMember(graph: A, member: "A") @join__unionMember(graph: A, member: "B") = A | B
type A @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") { id: ID! val: Int! @join__field(graph: B) }
type B @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") { id: ID! val: Int @join__field(graph: B) }
"#;

    // the units of A and B sit next to each other in one `_entities` selection
    #[test]
    fn entity_units_alias_fields_typed_apart() {
        for q in [
            "{ items { ... on A { val } ... on B { val } } }",
            "{ items { ...FA ...FB } } fragment FA on A { val } fragment FB on B { val }",
        ] {
            let texts = request_texts(VAL_APART, q);
            let ents = texts.iter().find(|t| t.contains("_entities")).unwrap();
            assert_eq!(ents.matches("{val}").count(), 1, "{q}\n{texts:#?}");
        }
        let (resp, _) = run_with(
            VAL_APART,
            "{ items { ... on A { val } ... on B { val } } }",
            |b| {
                if b.contains("_entities") {
                    r#"{"data":{"_entities":[{"val":1},{"val__B":null}]}}"#
                } else {
                    r#"{"data":{"items":[{"__typename":"A","id":"1"},{"__typename":"B","id":"2"}]}}"#
                }
            },
        );
        assert_eq!(resp, r#"{"data":{"items":[{"val":1},{"val":null}]}}"#);
    }

    // the subgraph doesn't know `Valued`: the fragment is split per object, side by side
    #[test]
    fn split_fragments_alias_fields_typed_apart() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { items: [Item!]! @join__field(graph: A) }
union Item @join__type(graph: A) @join__unionMember(graph: A, member: "A") @join__unionMember(graph: A, member: "B") = A | B
interface Valued @join__type(graph: B) { val: Int }
type A implements Valued @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__implements(graph: B, interface: "Valued") { id: ID! val: Int! }
type B implements Valued @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__implements(graph: B, interface: "Valued") { id: ID! val: Int }
"#;
        for q in [
            "{ items { ... on Valued { val } } }",
            "{ items { ... on Valued { val } ... on B { val } } }",
        ] {
            let texts = request_texts(SDL, q);
            assert_eq!(texts.len(), 1, "{q}\n{texts:#?}");
            assert_eq!(texts[0].matches("{val}").count(), 1, "{q}\n{texts:#?}");
        }
    }

    /// The alias `text` gives `name` (`<alias>:name`), panics when it isn't aliased
    fn alias_of<'t>(text: &'t str, name: &str) -> &'t str {
        let end = text
            .find(&format!(":{name}}}"))
            .unwrap_or_else(|| panic!("{name} not aliased in {text}"));
        let start = text[..end].rfind(['{', ' ']).unwrap() + 1;
        &text[start..end]
    }

    // the key `User` adds is `ID!`, the interface's own `id` next to it is `ID`: one gets an alias
    #[test]
    fn added_key_aliased_next_to_interface_field() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { node: Node @join__field(graph: A) }
interface Node @join__type(graph: A) { id: ID }
type User implements Node @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__implements(graph: A, interface: "Node") { id: ID! extra: String @join__field(graph: B) }
"#;
        for (q, want) in [
            (
                "{ node { id ... on User { extra } } }",
                r#"{"data":{"node":{"id":"1","extra":"x"}}}"#,
            ),
            (
                "{ node { ... on User { extra } id } }",
                r#"{"data":{"node":{"extra":"x","id":"1"}}}"#,
            ),
        ] {
            let texts = request_texts(SDL, q);
            let a = texts.iter().find(|t| t.contains("node")).unwrap();
            let alias = alias_of(a, "id").to_string();
            assert!(a.contains("{id ") || a.contains(" id "), "{q}\n{texts:#?}");
            let answer: &'static str =
                format!(r#"{{"data":{{"node":{{"__typename":"User","id":"1","{alias}":"1"}}}}}}"#)
                    .leak();
            let (resp, sent) = run_with(SDL, q, |b| {
                if b.contains("_entities") {
                    r#"{"data":{"_entities":[{"extra":"x"}]}}"#
                } else {
                    answer
                }
            });
            assert_eq!(resp, want, "{q}");
            let ents = sent.iter().find(|b| b.contains("_entities")).unwrap();
            assert!(ents.contains(r#""id":"1""#), "{q}\n{ents}");
        }
    }

    // B types `User.id` as `ID!`, `Admin.id` is `ID` there: the key added for `User` gets an alias
    #[test]
    fn added_key_aliased_where_its_subgraph_types_it_apart() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: B) { accounts: [Account!]! @join__field(graph: B) }
union Account @join__type(graph: B) @join__unionMember(graph: B, member: "User") @join__unionMember(graph: B, member: "Admin") = User | Admin
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") { id: ID @join__field(graph: A) @join__field(graph: B, type: "ID!") extra: String @join__field(graph: A) }
type Admin @join__type(graph: B) { id: ID }
"#;
        let q = "{ accounts { ... on Admin { id } ... on User { extra } } }";
        let texts = request_texts(SDL, q);
        let b = texts.iter().find(|t| t.contains("accounts")).unwrap();
        let alias = alias_of(b, "id").to_string();
        assert!(b.contains("...on Admin{id}"), "{texts:#?}");
        let answer: &'static str = format!(
            r#"{{"data":{{"accounts":[{{"__typename":"Admin","id":"a"}},{{"__typename":"User","{alias}":"u"}}]}}}}"#
        )
        .leak();
        let (resp, sent) = run_with(SDL, q, |b| {
            if b.contains("_entities") {
                r#"{"data":{"_entities":[{"extra":"x"}]}}"#
            } else {
                answer
            }
        });
        assert_eq!(resp, r#"{"data":{"accounts":[{"id":"a"},{"extra":"x"}]}}"#);
        let ents = sent.iter().find(|b| b.contains("_entities")).unwrap();
        assert!(ents.contains(r#""id":"u""#), "{ents}");
    }

    // A's own `Node` has no `tag`: folding into `... on Node { tag }` would be invalid there
    #[test]
    fn folding_needs_the_field_on_the_subgraphs_interface() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { nodes: [Node!]! @join__field(graph: A) }
interface Node @join__type(graph: A) @join__type(graph: B) { id: ID! tag: String @join__field(graph: B) }
type Book implements Node @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__implements(graph: A, interface: "Node") @join__implements(graph: B, interface: "Node") { id: ID! tag: String @join__field(graph: A) @join__field(graph: B) }
type Movie implements Node @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__implements(graph: A, interface: "Node") @join__implements(graph: B, interface: "Node") { id: ID! tag: String @join__field(graph: A) @join__field(graph: B) }
"#;
        let q = "{ nodes { ... on Book { tag } ... on Movie { tag } } }";
        let texts = request_texts_folded(SDL, q, true);
        assert_eq!(texts.len(), 1, "{texts:#?}");
        assert!(!texts[0].contains("...on Node"), "{texts:#?}");
        // `id` is on A's `Node`: asked for once
        let texts = request_texts_folded(
            SDL,
            "{ nodes { ... on Book { id } ... on Movie { id } } }",
            true,
        );
        assert_eq!(texts, ["{nodes{id __typename}}"]);
    }

    // A provides only `... on Book { title }` below `item`, C requires `... on Book { isbn }`:
    // the provided part doesn't cover it, `isbn` comes from B
    #[test]
    fn provides_with_other_type_conditions_dont_cover_requires() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
}
type Query @join__type(graph: A) { order: Order @join__field(graph: A, provides: "item { ... on Book { title } }") }
type Order @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  item: Media @join__field(graph: A, external: true) @join__field(graph: B) @join__field(graph: C, external: true)
  summary: String @join__field(graph: C, requires: "item { ... on Book { isbn } }")
}
union Media @join__type(graph: A) @join__type(graph: B) @join__type(graph: C) @join__unionMember(graph: A, member: "Book") @join__unionMember(graph: B, member: "Book") @join__unionMember(graph: B, member: "Movie") @join__unionMember(graph: C, member: "Book") = Book | Movie
type Book @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  title: String @join__field(graph: A, external: true) @join__field(graph: B)
  isbn: String @join__field(graph: B) @join__field(graph: C, external: true)
}
type Movie @join__type(graph: B, key: "id") { id: ID! }
"#;
        for q in [
            "{ order { summary } }",
            "{ order { item { ... on Book { title } } summary } }",
        ] {
            let texts = request_texts(SDL, q);
            let root = texts.iter().find(|t| t.starts_with("{order")).unwrap();
            assert!(!root.contains("isbn"), "{q}\n{texts:#?}");
            let isbn = texts
                .iter()
                .find(|t| t.contains("isbn"))
                .unwrap_or_else(|| panic!("{q}\n{texts:#?}"));
            assert!(isbn.contains("_entities"), "{q}\n{texts:#?}");
        }
    }

    // `tier` is fetched from C through the `email` key B has, and C requires `points` for it:
    // C's representation carries `points` too
    #[test]
    fn hop_key_owner_with_its_own_requires() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
  D @join__graph(name: "d", url: "")
}
type Query @join__type(graph: A) { user: User @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: B, key: "email") @join__type(graph: C, key: "email") @join__type(graph: D, key: "id") {
  id: ID! @join__field(graph: A) @join__field(graph: B) @join__field(graph: D)
  email: String! @join__field(graph: B) @join__field(graph: C)
  tier: String @join__field(graph: C, requires: "points") @join__field(graph: D, external: true)
  points: Int @join__field(graph: C, external: true) @join__field(graph: D)
  summary: String @join__field(graph: D, requires: "tier")
}
"#;
        let (resp, sent) = run_with(SDL, "{ user { id summary } }", |b| {
            if b.contains("summary") {
                r#"{"data":{"_entities":[{"summary":"S"}]}}"#
            } else if b.contains("tier") {
                r#"{"data":{"_entities":[{"tier":"gold"}]}}"#
            } else if b.contains("points") {
                r#"{"data":{"_entities":[{"points":5}]}}"#
            } else if b.contains("email") {
                r#"{"data":{"_entities":[{"email":"e"}]}}"#
            } else {
                r#"{"data":{"user":{"__typename":"User","id":"1"}}}"#
            }
        });
        assert_eq!(
            resp, r#"{"data":{"user":{"id":"1","summary":"S"}}}"#,
            "{sent:#?}"
        );
        let tier = sent.iter().find(|b| b.contains("{tier}")).unwrap();
        assert!(
            tier.contains(r#""email":"e""#) && tier.contains(r#""points":5"#),
            "{sent:#?}"
        );
        let summary = sent.iter().find(|b| b.contains("{summary}")).unwrap();
        assert!(summary.contains(r#""tier":"gold""#), "{sent:#?}");
    }

    // same, below a field the parent has: `profile { tier }` hops to C by `email` from A,
    // and C still needs `points` for `tier`
    #[test]
    fn nested_hop_key_owner_with_its_own_requires() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
  D @join__graph(name: "d", url: "")
}
type Query @join__type(graph: A) { user: User @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @join__type(graph: D, key: "id") {
  id: ID!
  profile: Profile @join__field(graph: A) @join__field(graph: D, external: true)
  summary: String @join__field(graph: D, requires: "profile { tier }")
}
type Profile @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: B, key: "email") @join__type(graph: C, key: "email") @join__type(graph: D, key: "id") {
  id: ID! @join__field(graph: A) @join__field(graph: B) @join__field(graph: D)
  email: String! @join__field(graph: B) @join__field(graph: C)
  tier: String @join__field(graph: C, requires: "points") @join__field(graph: D, external: true)
  points: Int @join__field(graph: C, external: true) @join__field(graph: D)
}
"#;
        let (resp, sent) = run_with(SDL, "{ user { summary } }", |b| {
            if b.contains("summary") {
                r#"{"data":{"_entities":[{"summary":"S"}]}}"#
            } else if b.contains("tier") {
                r#"{"data":{"_entities":[{"tier":"gold"}]}}"#
            } else if b.contains("points") {
                r#"{"data":{"_entities":[{"points":5}]}}"#
            } else if b.contains("email") {
                r#"{"data":{"_entities":[{"email":"e"}]}}"#
            } else {
                r#"{"data":{"user":{"__typename":"User","id":"1","profile":{"__typename":"Profile","id":"p"}}}}"#
            }
        });
        assert_eq!(resp, r#"{"data":{"user":{"summary":"S"}}}"#, "{sent:#?}");
        let tier = sent.iter().find(|b| b.contains("{tier}")).unwrap();
        assert!(
            tier.contains(r#""email":"e""#) && tier.contains(r#""points":5"#),
            "{sent:#?}"
        );
    }

    // a root field split between two owners keeps the @include it's under: off, neither
    // half is sent
    #[test]
    fn split_root_field_keeps_its_include() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) @join__type(graph: B) {
  box: Box @join__field(graph: A) @join__field(graph: B)
}
type Box @join__type(graph: A) @join__type(graph: B) {
  aField: String @join__field(graph: A)
  bField: String @join__field(graph: B)
}
"#;
        for q in [
            "query($show: Boolean!) { ... @include(if: $show) { box { aField bField } } }",
            "query($show: Boolean!) { ... on Query @include(if: $show) { box { aField bField } } }",
        ] {
            let (response, sent) = run_with_vars(SDL, q, br#"{"show":false}"#, |b| {
                if b.contains("bField") {
                    r#"{"data":{"box":{"bField":"b"}}}"#
                } else {
                    r#"{"data":{"box":{"aField":"a"}}}"#
                }
            });
            assert!(
                !response.contains("box") && sent.iter().all(|b| !b.contains("Field")),
                "{q}\n{response}\n{sent:#?}"
            );
            let (response, sent) = run_with_vars(SDL, q, br#"{"show":true}"#, |b| {
                if b.contains("bField") {
                    r#"{"data":{"box":{"bField":"b"}}}"#
                } else {
                    r#"{"data":{"box":{"aField":"a"}}}"#
                }
            });
            assert!(
                response.contains(r#""box":{"aField":"a","bField":"b"}"#),
                "{q}\n{response}\n{sent:#?}"
            );
        }
    }

    // the same nested fields under two type conditions: the entity fetch below takes the
    // items of both branches, not just the first one planned
    #[test]
    fn nested_entities_under_two_type_conditions_are_all_fetched() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { nodes: [Node!]! @join__field(graph: A) }
union Node @join__type(graph: A) @join__unionMember(graph: A, member: "TypeA") @join__unionMember(graph: A, member: "TypeB") = TypeA | TypeB
interface HasItem @join__type(graph: A) { item: Item }
type TypeA implements HasItem @join__implements(graph: A, interface: "HasItem") @join__type(graph: A) { item: Item }
type TypeB implements HasItem @join__implements(graph: A, interface: "HasItem") @join__type(graph: A) { item: Item }
type Item @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  sub: String @join__field(graph: B)
}
"#;
        for q in [
            "{ nodes { ... on TypeA { item { id sub } } ... on TypeB { item { id sub } } } }",
            "{ nodes { ... on TypeA { ...F } ... on TypeB { ...F } } } fragment F on HasItem { item { id sub } }",
            "{ nodes { ... on TypeA { item { id } } ... on TypeB { item { id sub } } ... on TypeA { item { sub } } } }",
        ] {
            let (response, sent) = run_with(SDL, q, |b| {
                if b.contains("\"1\"") && b.contains("\"2\"") {
                    r#"{"data":{"_entities":[{"sub":"x"},{"sub":"y"}]}}"#
                } else if b.contains("_entities") {
                    r#"{"data":{"_entities":[{"sub":"?"}]}}"#
                } else {
                    r#"{"data":{"nodes":[{"__typename":"TypeA","item":{"__typename":"Item","id":"1"}},{"__typename":"TypeB","item":{"__typename":"Item","id":"2"}}]}}"#
                }
            });
            assert!(
                response.contains(r#"{"item":{"id":"1","sub":"x"}},{"item":{"id":"2","sub":"y"}}"#),
                "{q}\n{response}\n{sent:#?}"
            );
        }
    }

    // a type clash replans the entity fetches; a deferred block reading a list another
    // block's fetch gets still waits on that fetch, not on whatever took its number
    #[test]
    fn deferred_list_read_survives_a_replan() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { node: Node @join__field(graph: A) me: User @join__field(graph: A) }
interface Node @join__type(graph: A) { id: ID! }
type User implements Node @join__implements(graph: A, interface: "Node") @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  profile: Profile @join__field(graph: A)
  reviews: [Review] @join__field(graph: B)
}
type Admin implements Node @join__implements(graph: A, interface: "Node") @join__type(graph: A, key: "id") {
  id: ID!
  profile: Profile @join__field(graph: A)
}
type Profile @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  f(a: Int): String @join__field(graph: B)
}
type Review @join__type(graph: B, key: "id") {
  id: ID!
  body: String @join__field(graph: B)
}
"#;
        let q = r#"{ node { ... on User { profile { v: f(a: 1) } } ... on Admin { profile { v: f(a: 2) } } } me { id ... @defer { reviews { id body } } ... @defer(label: "reader") { reviews { id } } } }"#;
        let planner = PlannerSchemas::new(SDL).unwrap();
        let program = planner
            .program(&input(&parse(q), &[], true), None, |_| usize::MAX, None)
            .unwrap();
        let mut run =
            crate::executor::execution::plan::OperationRun::new(&program, planner.schema(), b"{}");
        use crate::executor::projection::defer::{Incremental, IncrementalFormat};
        let mut parts = Incremental::new(IncrementalFormat::Spec, program.blocks.len(), vec![]);
        let (mut payloads, mut held, mut out) = (Vec::new(), Vec::new(), Vec::new());
        // everything but the reviews answered
        loop {
            out.clear();
            run.prepare_ready_requests(&mut out);
            if out.is_empty() {
                break;
            }
            for pr in out.drain(..) {
                let body = String::from_utf8(pr.body).unwrap();
                if body.contains("reviews") {
                    held.push(pr.ticket);
                    continue;
                }
                let reply: &'static str = if body.contains("_e0") {
                    r#"{"data":{"_e0":[],"_e1":[]}}"#
                } else {
                    r#"{"data":{"node":null,"me":{"__typename":"User","id":"u1"}}}"#
                };
                run.complete(pr.ticket, bytes::Bytes::from_static(reply.as_bytes()));
            }
        }
        for _ in 0..4 {
            if parts.step(&mut run, None, &mut payloads) {
                break;
            }
        }
        let before: Vec<String> = payloads
            .drain(..)
            .map(|p| String::from_utf8(p).unwrap())
            .collect();
        assert!(before.iter().all(|p| !p.contains("reviews")), "{before:#?}");
        for t in held {
            run.complete(
                t,
                bytes::Bytes::from_static(
                    br#"{"data":{"_entities":[{"reviews":[{"id":"r1","body":"b1"}]}]}}"#,
                ),
            );
        }
        while !parts.step(&mut run, None, &mut payloads) {}
        let after: String = payloads
            .into_iter()
            .map(|p| String::from_utf8(p).unwrap())
            .collect();
        // the reader's `reviews { id }` went out with the first block, earlier in the same
        // payload: it completes there, after the reviews came in
        assert!(
            after.contains(r#""reviews":[{"id":"r1","body":"b1"}]"#)
                && after.contains(r#""completed":[{"id":"0"},{"id":"1"}]"#),
            "{after}"
        );
    }

    // a field a @requires needs, with @fromContext arguments of its own: its context value
    // is fetched and sent with it
    #[test]
    fn required_field_with_context_arguments_gets_its_value() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
}
type Query @join__type(graph: A) { org: Org @join__field(graph: A) }
type Org @join__type(graph: A, key: "id") @context(name: "o") {
  id: ID!
  currency: String! @join__field(graph: A)
  user: User @join__field(graph: A)
}
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: C, key: "id") {
  id: ID!
  rate: Float @join__field(graph: B, contextArguments: [{context: "o", name: "cur", type: "String!", selection: "{ currency }"}]) @join__field(graph: C, external: true)
  total: Float @join__field(graph: C, requires: "rate")
}
"#;
        let (response, sent) = run_with(SDL, "{ org { user { total } } }", |b| {
            if b.contains("total") {
                r#"{"data":{"_entities":[{"total":2.0}]}}"#
            } else if b.contains("_entities") {
                r#"{"data":{"_entities":[{"rate":1.0}]}}"#
            } else {
                r#"{"data":{"org":{"__typename":"Org","id":"o1","currency":"USD","user":{"__typename":"User","id":"u"}}}}"#
            }
        });
        let rate = sent
            .iter()
            .find(|b| b.contains("rate("))
            .expect("rate request");
        assert!(
            rate.contains("$__context_0:String!") && rate.contains(r#""USD""#),
            "{rate}"
        );
        assert!(response.contains(r#""total":2.0"#), "{response}\n{sent:#?}");
    }

    // a parent field fetched again from another subgraph for a child only that one has:
    // its @fromContext arguments there get their values too
    #[test]
    fn refetched_parent_field_gets_its_context_value() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) { org: Org @join__field(graph: A) }
type Org @join__type(graph: A, key: "id") @context(name: "o") {
  id: ID!
  tok: String @join__field(graph: A)
  user: User @join__field(graph: A)
}
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  box: Box @join__field(graph: A) @join__field(graph: B, contextArguments: [{context: "o", name: "token", type: "String", selection: "{ tok }"}])
}
type Box @join__type(graph: A) @join__type(graph: B) {
  aField: String @join__field(graph: A)
  bField: String @join__field(graph: B)
}
"#;
        for q in [
            "{ org { user { box { aField bField } } } }",
            "{ org { user { box { bField } } } }",
        ] {
            let (response, sent) = run_with(SDL, q, |b| {
                if b.contains("_entities") {
                    r#"{"data":{"_entities":[{"box":{"bField":"b"}}]}}"#
                } else {
                    r#"{"data":{"org":{"__typename":"Org","id":"o1","tok":"T","user":{"__typename":"User","id":"u","box":{"aField":"a"}}}}}"#
                }
            });
            let b = sent
                .iter()
                .find(|b| b.contains("bField"))
                .expect("box request");
            assert!(
                b.contains("box(token:$__context_0)") && b.contains(r#""T""#),
                "{q}\n{b}"
            );
            assert!(response.contains(r#""bField":"b""#), "{q}\n{response}");
        }
    }

    // a root field of another subgraph under a nested `Query` field keeps the
    // conditions the nested field is under
    #[test]
    fn a_reentered_query_field_keeps_outer_conditions() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
}
type Query @join__type(graph: A) @join__type(graph: B) {
  node: Query @join__field(graph: A)
  aField: String @join__field(graph: A)
  bField: String @join__field(graph: B)
}
"#;
        for q in [
            "query($show: Boolean!) { node { aField } ... @include(if: $show) { node { bField } } }",
            "query($show: Boolean!) { node { aField } node @include(if: $show) { bField } }",
        ] {
            let (response, sent) = run_with_vars(SDL, q, br#"{"show":false}"#, |body| {
                if body.contains("bField") {
                    r#"{"data":{"bField":"b"}}"#
                } else {
                    r#"{"data":{"node":{"aField":"a"}}}"#
                }
            });
            assert!(
                !sent.iter().any(|b| b.contains("bField")),
                "{q}\n{response}\n{sent:#?}"
            );
        }
    }

    // a hop fetch whose key comes back under an alias still only runs when the field
    // that needs it does
    #[test]
    fn an_aliased_hop_key_fetch_follows_its_conditions() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
}
type Query @join__type(graph: A) { user: User @join__field(graph: A) }
type User @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") @join__type(graph: B, key: "email") @join__type(graph: C, key: "email") {
  id: ID!
  otherField: String @join__field(graph: A)
  email: String @join__field(graph: B) @join__field(graph: C)
  secret: String @join__field(graph: C)
}
"#;
        let q =
            "query($show: Boolean!) { user { id email: otherField secret @include(if: $show) } }";
        let (response, sent) = run_with_vars(
            SDL,
            q,
            br#"{"show":false}"#,
            |_| r#"{"data":{"user":{"__typename":"User","id":"1","email":"o"}}}"#,
        );
        assert_eq!(sent.len(), 1, "{response}\n{sent:#?}");
    }

    // a byte order mark is ignored like whitespace: the same arguments still merge
    #[test]
    fn arguments_with_a_bom_merge() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { f(x: Int): T }
type T @join__type(graph: A) { a: Int b: Int }
"#;
        let texts = request_texts(SDL, "{ f(x:\u{feff}1) { a } f(x: 1) { b } }");
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert_eq!(texts[0].matches("f(").count(), 1, "{texts:?}");
    }

    // a nested list planned under one type condition and reused under another still
    // links the second branch's @fromContext values
    #[test]
    fn a_reused_nested_list_links_each_branchs_context() {
        const SDL: &str = r#"
schema { query: Query }
enum join__Graph {
  A @join__graph(name: "a", url: "")
  B @join__graph(name: "b", url: "")
  C @join__graph(name: "c", url: "")
}
type Query @join__type(graph: A) { nodes: [Node] @join__field(graph: A) }
interface Node @join__type(graph: A) { id: ID! }
type TypeA implements Node @join__implements(graph: A, interface: "Node") @join__type(graph: A) {
  id: ID!
  box: BoxA @join__field(graph: A)
}
type TypeB implements Node @join__implements(graph: A, interface: "Node") @join__type(graph: A) {
  id: ID!
  box: BoxB @join__field(graph: A)
}
type BoxA @join__type(graph: A, key: "id") @join__type(graph: C, key: "id") @context(name: "ctx") {
  id: ID!
  cur: String @join__field(graph: C)
  item: Item @join__field(graph: A)
}
type BoxB @join__type(graph: A, key: "id") @join__type(graph: C, key: "id") @context(name: "ctx") {
  id: ID!
  cur: String @join__field(graph: C)
  item: Item @join__field(graph: A)
}
type Item @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  price: Int @join__field(graph: B, contextArguments: [{context: "ctx", name: "cur", type: "String", selection: "{ cur }"}])
}
"#;
        let texts = request_texts(
            SDL,
            "{ nodes { ... on TypeA { box { item { ...F } } } ... on TypeB { box { item { ...F } } } } } fragment F on Item { price }",
        );
        let c = texts.iter().find(|t| t.contains("cur")).expect("C request");
        assert!(c.contains("BoxA") && c.contains("BoxB"), "{texts:#?}");
    }

    /// A named spread that becomes an inline fragment in a subgraph request keeps only its
    /// `@include`/`@skip`: other directives may not fit an inline fragment
    #[test]
    fn spread_written_inline_keeps_only_its_conditions() {
        use crate::query_planner::tests::testkit::build_query_plan_with_defaults;
        use crate::query_planner::utils::parsing::parse_operation;
        for query in [
            "query ($t: Boolean!) { ...F @audit @include(if: $t) } fragment F on Query { products { id name } }",
            "{ products { ...G @audit } } fragment G on Product { name isAvailable }",
            "{ products { ...G @audit } product(id: 1) { ...G @audit } } fragment G on Product { name isAvailable }",
        ] {
            let plan = build_query_plan_with_defaults(
                "fixture/tests/mutations.supergraph.graphql",
                parse_operation(query),
            )
            .unwrap()
            .to_string();
            assert!(!plan.contains("@audit"), "{query}\n{plan}");
            assert!(plan.contains("name"), "{query}\n{plan}");
        }
    }
}

/// Names each request the forwarding config picks `<name>__<fetch id>`, in its text and as
/// `operationName`. Fetch ids start at 2, as the usual pipeline counts them.
fn name_requests(
    program: &mut crate::executor::program::ExecutionProgram,
    name: &str,
    config: &OperationNameForwardConfig,
) {
    for (i, r) in program.requests.iter_mut().enumerate() {
        if !config.should_forward(&r.sg_name) {
            continue;
        }
        let full = format!("{name}__{}", i + 2);
        let Some(head) = named_head(&r.body_prefix, &full) else {
            continue;
        };
        r.body_prefix = head.into_boxed_slice();
        // the heads of a @fromContext request that goes out other ways are named too
        let Some(ctx) = r.ctx.as_mut() else {
            continue;
        };
        ctx.name = Some(full.as_str().into());
        for split in ctx.by_type.iter_mut() {
            if let Some(named) = named_head(&split.head, &full) {
                split.head = named.into_boxed_slice();
            }
        }
    }
}

/// Request head `head` (`{"query":"…","variables":{`) with operation name `full`
fn named_head(head: &[u8], full: &str) -> Option<Vec<u8>> {
    const HEAD: &[u8] = b"{\"query\":\"";
    let text = head.strip_prefix(HEAD)?;
    let mut quoted = Vec::with_capacity(full.len() + 2);
    let _ = sonic_rs::to_writer(&mut quoted, &full);
    // the text ends where the head's `","variables":{` starts
    let text_end = text.len().checked_sub(b"\",\"variables\":{".len())?;
    let (text, tail) = text.split_at(text_end);
    // the name goes after the query, so the body still starts with `{"query":"`: the
    // subscription check, APQ and plugins read the text there
    let mut out = Vec::with_capacity(head.len() + 2 * full.len() + 32);
    out.extend_from_slice(HEAD);
    // `{…}` is a query (a mutation's own requests are printed with their keyword), the
    // others take the name after their keyword
    let keyword = [&b"query"[..], b"mutation", b"subscription"]
        .into_iter()
        .find(|k| text.starts_with(k));
    let rest = match keyword {
        Some(k) => {
            out.extend_from_slice(k);
            &text[k.len()..]
        }
        None => {
            out.extend_from_slice(b"query");
            text
        }
    };
    out.push(b' ');
    // the name inside the text, without its quotes
    out.extend_from_slice(&quoted[1..quoted.len() - 1]);
    if rest.first() == Some(&b'{') {
        out.push(b' ');
    }
    out.extend_from_slice(rest);
    out.extend_from_slice(b"\",\"operationName\":");
    out.extend_from_slice(&quoted);
    out.extend_from_slice(&tail[1..]);
    Some(out)
}

/// Why `PlannerSchemas::program` has no program
#[derive(Debug, Clone)]
pub enum ProgramError {
    /// The document has no operation to plan: validation catches it, unless a plugin skipped it
    Invalid(op::OpError),
    /// The planner can't plan the operation: what it ran into, and where
    Unplannable(std::borrow::Cow<'static, str>),
    /// The operation doesn't fit the program's u16 ids: what's too large
    TooLarge(&'static str),
}

impl ProgramError {
    /// What the planner ran into at `spot`, and where
    fn at(s: &schema::Schema, spot: &plan::PlanningIssue) -> Self {
        if spot.kind == plan::IssueKind::TimedOut {
            return ProgramError::Unplannable(spot.kind.as_str().into());
        }
        let t = if spot.ty == schema::NONE {
            "?"
        } else {
            s.type_name(spot.ty)
        };
        let f = if spot.field == schema::NONE {
            ""
        } else {
            s.names.name(spot.field)
        };
        ProgramError::Unplannable(format!("{} at {t}.{f}", spot.kind.as_str()).into())
    }
}

impl From<op::OpError> for ProgramError {
    fn from(e: op::OpError) -> Self {
        ProgramError::Invalid(e)
    }
}

impl From<&'static str> for ProgramError {
    fn from(why: &'static str) -> Self {
        ProgramError::Unplannable(why.into())
    }
}
