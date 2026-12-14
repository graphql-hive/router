//! Plans an operation with the planner (`planner`) and builds the program the executor runs
//! (`program`); an operation it can't plan is a `ProgramError`. Also turns a plan into the
//! query plan shown to clients and plugins (`plan_nodes`).

use crate::executor::execution::operation_name::OperationNameForwardConfig;

use crate::fast_exec::program::{defer_dir, SPREAD};
use crate::query_planner::ast::defer::{
    DeferDisplay, DeferId, DeferLayout, DeferPart, PartPathSegment,
};
use crate::query_planner::planner::doc;
use crate::query_planner::planner::lex::{push_min, FxMap};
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

/// The supergraph as the fast planner reads it. It borrows the SDL it was loaded from.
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
        // ponytail: forgets every set at the cap, an LRU if requests cycle through more sets
        if variants.len() >= VARIANTS {
            variants.clear();
        }
        Some(std::sync::Arc::clone(
            variants
                .entry(on)
                .or_insert_with(|| std::sync::Arc::new(schema)),
        ))
    }

    pub fn schema(&self) -> &schema::Schema<'s> {
        &self.schema
    }

    /// The plan for `query` as text (see `crate::query_planner::planner::display`), with override labels `on` (see
    /// `active_label_mask`). For people and snapshots: dev-cli and the planner tests.
    pub fn render(&self, query: &str, on: u64) -> Result<String, String> {
        let held;
        let s = if on == 0 {
            &self.schema
        } else {
            held = self
                .schema_for_mask(on)
                .ok_or("can't load the supergraph for these override labels")?;
            &*held
        };
        let op = op::parse(query, s)?;
        let p = plan::plan(s, &op);
        Ok(crate::query_planner::planner::display::render(
            &p,
            &print::requests(&p),
        ))
    }

    /// The fast pipeline's program for `query`, or the reason it can't run it yet. Cached by
    /// the plan cache, see `plan_operation_with_cache`.
    ///
    /// `forwarded` is the operation's name and which subgraphs get it, the name is part of the
    /// request text, so it's baked in here.
    #[allow(clippy::too_many_arguments)]
    pub fn program(
        &self,
        query: &str,
        // which operation of the document, when it has several
        operation_name: Option<&str>,
        forwarded: Option<(&str, &OperationNameForwardConfig)>,
        reuse: bool,
        labels: u64,
        // the most `_entities` aliases one request to the subgraph carries
        max_aliases: impl Fn(&str) -> usize,
        // the types and fields the request may not see, see `op::mask_fields`
        denied: Option<op::Denied>,
        // written fields the plugins' filters took out, as indexes into the parse's field
        // table (`OperationFilterOutput::rejected_fields`)
        rejected: &[u32],
        // `@defer` makes parts (it's on)
        defer: bool,
        // the parse stage's parse of `query`, when this request made it
        parsed: Option<&super::planner::doc::Parsed>,
    ) -> Result<std::sync::Arc<crate::fast_exec::ExecutionProgram>, ProgramError> {
        let held;
        let s = if labels == 0 {
            &self.schema
        } else {
            held = self
                .schema_for_mask(labels)
                .ok_or(ProgramError::Unplannable(
                    "the supergraph can't load with these override labels",
                ))?;
            &*held
        };
        let held_doc;
        let doc = match parsed.filter(|p| p.text() == query) {
            Some(parsed) => parsed.doc(),
            None => {
                held_doc = super::planner::doc::parse(query)
                    .map_err(|_| ProgramError::Unplannable("the operation doesn't parse"))?;
                &held_doc
            }
        };
        let mut op = op::from_doc(doc, s, operation_name).map_err(ProgramError::Invalid)?;
        if let Some(denied) = denied {
            op.masked = op::mask_fields(s, &op, denied);
        }
        if !rejected.is_empty() {
            op::mask_written(&mut op, doc, rejected);
        }
        let p = plan::plan_with(s, &op, reuse);
        // nothing can fetch what the operation asks for there
        if let Some(spot) = p.spots.first() {
            return Err(ProgramError::Unplannable(spot.kind.as_str()));
        }
        let requests = print::requests_capped(&p, |sg| max_aliases(s.sg_names[sg as usize]));
        let opts = crate::fast_exec::program::CompileOptions {
            entity_reuse: reuse,
            defer,
            describe_reuse: false,
        };
        let mut program = crate::fast_exec::build_for(s, &p, &requests, opts);
        let mut masked: Vec<u32> = (op.fields.iter().zip(&op.masked))
            .filter(|(_, &out)| out)
            .map(|(f, _)| f.name_span.0)
            .collect();
        masked.sort_unstable();
        program.masked = masked.into();
        if let Some((name, config)) = forwarded {
            name_requests(&mut program, name, config);
        }
        cap_waves(&mut program, &max_aliases);
        Ok(std::sync::Arc::new(program))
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
        let args = (query, None, labels, flat_defer, None, &[][..], None, false);
        self.with_plan(supergraph, args, &|_| usize::MAX, |_, _, _, plan| plan)
            .ok()
    }

    /// `plan_with` for a request: the operation called `name`, without what authorization
    /// `denied` it or what the plugins' filters took out (`rejected`, see `program`), so it shows
    /// what the request runs
    #[allow(clippy::too_many_arguments)]
    pub fn exposed_plan(
        &self,
        query: &str,
        name: Option<&str>,
        labels: u64,
        flat_defer: bool,
        denied: Option<op::Denied<'_>>,
        rejected: &[u32],
        parsed: Option<&super::planner::doc::Parsed>,
        // like `program`'s, so it shows the requests that run
        reuse: bool,
        max_aliases: &dyn Fn(&str) -> usize,
    ) -> Result<display::FetchPlan, String> {
        let args = (
            query, name, labels, flat_defer, denied, rejected, parsed, reuse,
        );
        self.with_requests(args, max_aliases, |_, p, reqs| {
            if flat_defer {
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
    ) -> Result<(QueryPlan<Planning>, crate::fast_exec::ExecutionProgram), String> {
        let args = (
            parsed.text(),
            name,
            labels,
            true,
            None,
            &[][..],
            Some(parsed),
            entity_reuse,
        );
        self.with_plan(supergraph, args, max_aliases, |s, p, requests, plan| {
            if !entity_reuse {
                let mut program = crate::fast_exec::build_for(s, p, requests, Default::default());
                cap_waves(&mut program, max_aliases);
                return Ok((plan, program));
            }
            let (mut program, described) = crate::fast_exec::build_described(s, p, requests);
            cap_waves(&mut program, max_aliases);
            let mut node = plan.into_node();
            if let Some(node) = node.as_mut() {
                show_reuse(node, &program, &described)?;
            }
            let plan = QueryPlan::new(node).map_err(|e| e.to_string())?;
            Ok((plan, program))
        })?
    }
    /// The plan nodes for `exposed_plan`'s arguments, handed to `then` with the planner's plan
    /// and requests they came from
    fn with_plan<R>(
        &self,
        supergraph: &SupergraphState,
        args: PlanArgs<'_>,
        max_aliases: &dyn Fn(&str) -> usize,
        then: impl FnOnce(&schema::Schema, &plan::Plan, &[print::Request], QueryPlan<Planning>) -> R,
    ) -> Result<R, String> {
        let flat_defer = args.3;
        self.with_requests(args, max_aliases, |s, p, requests| {
            let plan = plan_nodes(s, p, requests, flat_defer, supergraph)?;
            Ok(then(s, p, requests, plan))
        })
    }

    /// The planner's plan and requests for `exposed_plan`'s arguments, handed to `then`
    fn with_requests<R>(
        &self,
        (query, name, labels, _, denied, rejected, parsed, reuse): PlanArgs<'_>,
        max_aliases: &dyn Fn(&str) -> usize,
        then: impl FnOnce(&schema::Schema, &plan::Plan, &[print::Request]) -> Result<R, String>,
    ) -> Result<R, String> {
        let no = |why: &str| Err(why.to_string());
        let held;
        let s = if labels == 0 {
            &self.schema
        } else {
            held = self
                .schema_for_mask(labels)
                .ok_or("the supergraph can't load with these override labels")?;
            &*held
        };
        let held_doc;
        let doc = match parsed.filter(|p| p.text() == query) {
            Some(parsed) => parsed.doc(),
            None => {
                held_doc = super::planner::doc::parse(query).map_err(|e| e.to_string())?;
                &held_doc
            }
        };
        let mut op = op::from_doc(doc, s, name)?;
        if let Some(denied) = denied {
            op.masked = op::mask_fields(s, &op, denied);
        }
        if !rejected.is_empty() {
            op::mask_written(&mut op, doc, rejected);
        }
        let p = plan::plan_with(s, &op, reuse);
        if !p.spots.is_empty() {
            return no("nothing can fetch some of the fields");
        }
        // the planner reads context values only in entity fetches
        debug_assert!(p.fetches.iter().all(|x| x.ctx.is_empty() || x.is_entity()));
        let requests = print::requests_capped(&p, |sg| max_aliases(s.sg_names[sg as usize]));
        then(s, &p, &requests)
    }
}

/// Puts the program's entity reuse on the plan nodes: `entityReuse` on each fetch or batch alias
/// that copies, and the requests it copies from in `depends_on`
fn show_reuse(
    node: &mut PlanNode<Planning>,
    program: &crate::fast_exec::ExecutionProgram,
    described: &[crate::fast_exec::program::DescribedReuse],
) -> Result<(), String> {
    let of = |id: FetchId| {
        let i = id.0 - 1;
        let waits = program.requests[i as usize]
            .deps
            .iter()
            .map(|&d| FetchId(d + 1));
        (described.iter().filter(move |d| d.request == i), waits)
    };
    match node {
        PlanNode::Sequence(n) => n
            .nodes
            .iter_mut()
            .try_for_each(|n| show_reuse(n, program, described)),
        PlanNode::Parallel(n) => n
            .nodes
            .iter_mut()
            .try_for_each(|n| show_reuse(n, program, described)),
        PlanNode::Flatten(n) => show_reuse(&mut n.node, program, described),
        PlanNode::Fetch(fetch) if fetch.requires.is_some() => {
            let (reuse, waits) = of(fetch.id);
            for d in reuse {
                fetch.entity_reuse = Some(std::sync::Arc::new(entity_reuse(d)?));
            }
            for w in waits {
                if !fetch.depends_on.contains(&w) {
                    fetch.depends_on.push(w);
                    fetch.reuse_waits.push(w);
                }
            }
            Ok(())
        }
        PlanNode::BatchFetch(batch) => {
            let (reuse, waits) = of(batch.id);
            for d in reuse {
                let alias = &mut batch.entity_batch.aliases[d.alias as usize];
                alias.entity_reuse = Some(std::sync::Arc::new(entity_reuse(d)?));
            }
            for w in waits {
                if !batch.depends_on.contains(&w) {
                    batch.depends_on.push(w);
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// `d` as the plan writes it: sources as flatten paths, the copied fields as a selection on the
/// entity type, `key: name` where the response key isn't the field's name
fn entity_reuse(d: &crate::fast_exec::program::DescribedReuse) -> Result<EntityReuse, String> {
    let sources = d
        .sources
        .iter()
        .map(|steps| {
            let mut segments = Vec::new();
            for (key, on, list) in steps {
                if let Some(on) = on {
                    segments.push(PathSegment::TypeCondition(Box::new(
                        TypeCondition::from_names([&**on]),
                    )));
                }
                segments.push(PathSegment::Field(key.clone()));
                for _ in 0..*list {
                    segments.push(PathSegment::List);
                }
            }
            segments.into()
        })
        .collect();
    let mut text = format!("{{...on {}{{", d.ty);
    for (i, (key, name)) in d.copy.iter().enumerate() {
        if i > 0 {
            text.push(' ');
        }
        if key != name {
            text.push_str(key);
            text.push(':');
        }
        text.push_str(name);
    }
    text.push_str("}}");
    let bad = || format!("entity reuse copies an unreadable selection: {text}");
    let parsed = doc::parse(&text).map_err(|_| bad())?;
    let op = parsed.ops.first().ok_or_else(bad)?;
    let copy = RequiresSelectionSet::from_doc(&parsed, op.set).ok_or_else(bad)?;
    Ok(EntityReuse { sources, copy })
}

/// The router's plan nodes for the planner's `p` and its `requests`
fn plan_nodes(
    s: &schema::Schema,
    p: &plan::Plan,
    requests: &[print::Request],
    flat_defer: bool,
    supergraph: &SupergraphState,
) -> Result<QueryPlan<Planning>, String> {
    // the request each fetch went into
    let mut owner = vec![0u32; p.fetches.len()];
    for (i, r) in requests.iter().enumerate() {
        for &f in r.aliases.iter().flat_map(|a| &a.fetches) {
            owner[f as usize] = i as u32;
        }
    }
    let id = |i: u32| FetchId(i + 1);
    // a request runs when one of its fetches can, under a parent that runs (requests come
    // after the ones they read). One that never runs is left out, like the router does.
    let mut runs = vec![false; requests.len()];
    for (i, r) in requests.iter().enumerate() {
        runs[i] = r.aliases.iter().flat_map(|a| &a.fetches).any(|&f| {
            let parent = p.fetches[f as usize].parent;
            run_if(p, &[f]).is_some()
                && (parent == schema::NONE
                    || owner[parent as usize] as usize == i
                    || runs[owner[parent as usize] as usize])
        });
    }

    let mut waves: Vec<(u32, Vec<PlanNode<Planning>>)> = Vec::new();
    for (i, r) in requests.iter().enumerate() {
        if !runs[i] {
            continue;
        }
        let i = i as u32;
        let first = &p.fetches[r.aliases[0].fetches[0] as usize];
        let mut depends_on = FetchIdList::new();
        for &f in r.aliases.iter().flat_map(|a| &a.fetches) {
            let x = &p.fetches[f as usize];
            for &d in std::iter::once(&x.parent).chain(&x.extra_dependencies) {
                if d == schema::NONE || owner[d as usize] == i || !runs[owner[d as usize] as usize]
                {
                    continue;
                }
                let d = id(owner[d as usize]);
                if !depends_on.contains(&d) {
                    depends_on.push(d);
                }
            }
        }
        let at_root = !r.entity && !first.is_nested_query;
        // a mutation field starts once everything before it is done, its whole value
        // included: the planner gives it the wave after all of that
        if at_root && p.op.mutation {
            for (j, earlier) in requests[..i as usize].iter().enumerate() {
                let j = id(j as u32);
                if earlier.wave < r.wave && !depends_on.contains(&j) {
                    depends_on.push(j);
                }
            }
        }

        let service_name = s.sg_names[r.sg as usize].to_string();
        let node = if !r.entity {
            let parsed = doc::parse(&r.text).map_err(|_| UNREADABLE)?;
            let root = supergraph.expect_root_type_name(Some(&kind(&parsed)));
            let mut fetch = fetch_node(id(i), service_name, &r.text, root, depends_on, supergraph)
                .ok_or(UNREADABLE)?;
            fetch.run_if = run_if(p, &r.aliases[0].fetches).flatten();
            if at_root && p.op.subscription {
                // first in the plan: the executor runs what follows it on each event
                PlanNode::Subscription(Box::new(SubscriptionNode { primary: fetch }))
            } else if at_root {
                PlanNode::Fetch(Box::new(fetch))
            } else {
                // a root query merged in at a path
                PlanNode::Flatten(FlattenNode {
                    path: path(p, first.path),
                    node: Box::new(PlanNode::Fetch(Box::new(fetch))),
                })
            }
        } else if r.aliases.len() == 1 && r.aliases[0].fetches.len() == 1 {
            let mut fetch = fetch_node(id(i), service_name, &r.text, "", depends_on, supergraph)
                .ok_or(UNREADABLE)?;
            fetch.requires = Some(requires(p, &r.aliases[0].fetches).ok_or(REQUIRES)?);
            fetch.run_if = run_if(p, &r.aliases[0].fetches).flatten();
            fetch.input_rewrites = input_rewrites(p, &r.aliases[0].fetches);
            fetch.context = context(p, &r.aliases[0].fetches);
            PlanNode::Flatten(FlattenNode {
                path: path(p, first.path),
                node: Box::new(PlanNode::Fetch(Box::new(fetch))),
            })
        } else {
            // one alias at several paths is written as a single `_entities` call
            let text = if r.aliases.len() == 1 {
                let reps = p.batch_reps_name(0);
                r.text
                    .replacen("$representations:", &format!("${reps}:"), 1)
                    .replacen(
                        "_entities(representations:$representations)",
                        &format!("_e0:_entities(representations:${reps})"),
                        1,
                    )
            } else {
                r.text.clone()
            };
            let fetch = fetch_node(id(i), service_name, &text, "", depends_on, supergraph)
                .ok_or(UNREADABLE)?;
            let mut aliases = Vec::with_capacity(r.aliases.len());
            for (a, alias) in r.aliases.iter().enumerate() {
                let mut merge_paths: Vec<FlattenNodePath> = Vec::new();
                for &f in &alias.fetches {
                    let at = path(p, p.fetches[f as usize].path);
                    if !merge_paths.contains(&at) {
                        merge_paths.push(at);
                    }
                }
                let name = format!("_e{a}");
                // an alias that never runs stays in the operation: no group holds for it, so
                // it sends no representations
                let run_if = run_if(p, &alias.fetches).unwrap_or(Some(Vec::new()));
                aliases.push(EntityBatchAlias {
                    alias: name,
                    representations_variable_name: p.batch_reps_name(a),
                    merge_paths: merge_paths.into(),
                    requires: requires(p, &alias.fetches).ok_or(REQUIRES)?,
                    input_rewrites: input_rewrites(p, &alias.fetches),
                    output_rewrites: None,
                    context: context(p, &alias.fetches),
                    run_if,
                    entity_reuse: None,
                });
            }
            PlanNode::BatchFetch(Box::new(BatchFetchNode {
                id: fetch.id,
                service_name: fetch.service_name,
                variable_usages: fetch.variable_usages,
                operation_kind: fetch.operation_kind,
                operation: fetch.operation,
                custom_scalar_paths: fetch.custom_scalar_paths,
                entity_batch: EntityBatch { aliases },
                defer: None,
                depends_on: fetch.depends_on,
                completes: FetchIdList::from_slice(&[fetch.id]),
            }))
        };
        let mut node = node;
        if !flat_defer && r.defer != schema::NONE {
            set_defer(&mut node, DeferId::from_index(r.defer as usize));
        }
        match waves.last_mut() {
            Some((wave, nodes)) if *wave == r.wave => nodes.push(node),
            _ => waves.push((r.wave, vec![node])),
        }
    }
    let nodes = waves
        .into_iter()
        .map(|(_, nodes)| PlanNode::parallel(nodes))
        .collect::<Vec<_>>();
    let node = (!nodes.is_empty()).then(|| PlanNode::sequence(nodes));
    QueryPlan::new(node).map_err(|e| e.to_string())
}

const UNREADABLE: &str = "the router can't read its own subgraph operation back";
const REQUIRES: &str = "a fetch's requires can't be written as a selection";

/// `exposed_plan`'s arguments: query, operation name, labels, flat `@defer`, denied, rejected,
/// the parse
/// How many @fromContext waves one request of each entity call carries: every wave repeats
/// all of the request's aliases, so the subgraph's alias limit divided by them
fn cap_waves(
    program: &mut crate::fast_exec::ExecutionProgram,
    max_aliases: &dyn Fn(&str) -> usize,
) {
    for r in program.requests.iter_mut() {
        let n = match &r.kind {
            crate::fast_exec::program::RequestKind::Entities(aliases) => aliases.len().max(1),
            _ => continue,
        };
        let max = max_aliases(&r.sg_name);
        if let Some(ctx) = r.ctx.as_mut() {
            ctx.waves_per_request = (max / n).clamp(1, crate::fast_exec::program::GROUP_WAVES);
        }
    }
}

type PlanArgs<'a> = (
    &'a str,
    Option<&'a str>,
    u64,
    bool,
    Option<op::Denied<'a>>,
    &'a [u32],
    Option<&'a super::planner::doc::Parsed>,
    // planned for entity reuse
    bool,
);

/// Marks the fetch `node` runs as one for the deferred part `id`
fn set_defer(node: &mut PlanNode<Planning>, id: DeferId) {
    match node {
        PlanNode::Fetch(fetch) => fetch.defer = Some(id),
        PlanNode::BatchFetch(batch) => batch.defer = Some(id),
        PlanNode::Flatten(flatten) => set_defer(&mut flatten.node, id),
        _ => {}
    }
}

/// The planner's `@defer` blocks as the exposed plan shows them: where each one is, its label,
/// and what the primary part and each block deliver
fn defer_layout(p: &plan::Plan) -> DeferLayout {
    let op = &p.op;
    let under = |parent: u32| -> Vec<u32> {
        p.defers
            .iter()
            .filter(|d| d.parent == parent)
            .map(|d| d.inline)
            .collect()
    };
    let parts = p
        .defers
        .iter()
        .map(|d| DeferPart {
            label: defer_dir(op.text(frag_dirs(op, d.inline)))
                .and_then(|(label, _)| label.map(String::from)),
            parent: (d.parent != schema::NONE).then(|| DeferId::from_index(d.parent as usize)),
            path: p
                .paths
                .segments(d.path)
                .into_iter()
                .flat_map(|(key, list, _)| {
                    std::iter::once(PartPathSegment::Key(p.key_name(key).to_string())).chain(
                        std::iter::repeat_n(PartPathSegment::AnyIndex, list as usize),
                    )
                })
                .collect(),
            position: (d.inline as usize, 0),
            reads_from: Vec::new(),
        })
        .collect();
    let display = DeferDisplay {
        primary: subselection(op, op.root, &under(schema::NONE)),
        parts: (0..p.defers.len() as u32)
            .map(|d| subselection(op, frag_set(op, p.defers[d as usize].inline), &under(d)))
            .collect(),
    };
    DeferLayout {
        parts,
        display,
        if_variables: Vec::new(),
    }
}

/// The directives of a deferred fragment: an inline fragment, or a spread (`SPREAD`)
fn frag_dirs(op: &op::Op, frag: u32) -> op::Span {
    match frag.checked_sub(SPREAD) {
        Some(spread) => op.spreads[spread as usize].dirs,
        None => op.inlines[frag as usize].dirs,
    }
}

fn frag_set(op: &op::Op, frag: u32) -> u32 {
    match frag.checked_sub(SPREAD) {
        Some(spread) => op.frags[op.spreads[spread as usize].frag as usize].set,
        None => op.inlines[frag as usize].set,
    }
}

/// The client's selection `set` as written, `{ a b { c } }`, without the deferred fragments
/// in `deferred`. `None` when nothing is left.
fn subselection(op: &op::Op, set: u32, deferred: &[u32]) -> Option<String> {
    let mut out = String::new();
    write_set(op, set, deferred, &mut out);
    (!out.is_empty()).then(|| out.trim_start().to_string())
}

fn write_set(op: &op::Op, set: u32, deferred: &[u32], out: &mut String) {
    let mut body = String::new();
    for &sel in op.set(set) {
        let at = body.len();
        body.push(' ');
        match sel {
            op::Sel::Field(i) => {
                let f = &op.fields[i as usize];
                if let Some(alias) = f.alias {
                    body.push_str(op.text(alias));
                    body.push_str(": ");
                }
                push_min(&mut body, op.text(f.name_span));
                push_args(&mut body, op.text(f.args));
                write_dirs(op, f.dirs, &mut body);
                write_set(op, f.set, deferred, &mut body);
            }
            op::Sel::Inline(i) if deferred.contains(&i) => body.truncate(at),
            op::Sel::Inline(i) => {
                let inline = &op.inlines[i as usize];
                body.push_str("...");
                if let Some(cond) = inline.cond {
                    body.push_str(" on ");
                    body.push_str(op.text(cond));
                }
                write_dirs(op, inline.dirs, &mut body);
                write_set(op, inline.set, deferred, &mut body);
            }
            op::Sel::Spread(i) if deferred.contains(&(i + SPREAD)) => body.truncate(at),
            op::Sel::Spread(i) => {
                let spread = &op.spreads[i as usize];
                let frag = &op.frags[spread.frag as usize];
                body.push_str("... on ");
                body.push_str(op.text(frag.cond));
                write_dirs(op, spread.dirs, &mut body);
                write_set(op, frag.set, deferred, &mut body);
            }
        }
    }
    if body.is_empty() {
        return;
    }
    out.push_str(" {");
    out.push_str(&body);
    out.push_str(" }");
}

/// Arguments as written, one space after each `:` (outside strings), like plans print them
fn push_args(out: &mut String, args: &str) {
    let mut min = String::new();
    push_min(&mut min, args);
    let mut in_string = false;
    let mut escaped = false;
    for c in min.chars() {
        out.push(c);
        match c {
            _ if escaped => escaped = false,
            '\\' if in_string => escaped = true,
            '"' => in_string = !in_string,
            ':' if !in_string => out.push(' '),
            _ => {}
        }
    }
}

/// The directives as written, `@defer` left out: the plan says it already
fn write_dirs(op: &op::Op, dirs: op::Span, out: &mut String) {
    let text = op.text(dirs).trim();
    if text.is_empty() || text.starts_with("@defer") {
        return;
    }
    out.push(' ');
    push_min(out, text);
}

/// A representation of an interface object goes out as the interface: the subgraph only
/// knows that type
fn input_rewrites(p: &plan::Plan, fetches: &[u32]) -> Option<Vec<FetchRewrite>> {
    let mut out = Vec::new();
    for &f in fetches {
        let x = &p.fetches[f as usize];
        for r in x.reps.iter().filter(|r| p.s.is_iobj(r.ty, x.sg)) {
            let name = p.s.type_name(r.ty);
            let rewrite = FetchRewrite::ValueSetter(ValueSetter {
                path: vec![
                    FetchNodePathSegment::typename_equals_from_type(name.to_string()),
                    FetchNodePathSegment::Key("__typename".to_string()),
                ],
                set_value_to: name.to_string(),
            });
            if !out.contains(&rewrite) {
                out.push(rewrite);
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

/// The `@fromContext` values the fetches send: a variable each, and where it's read from,
/// going up from the entity to the ancestor that set it
fn context(p: &plan::Plan, fetches: &[u32]) -> Option<Box<FetchContext>> {
    let s = p.s;
    let mut variables = Vec::new();
    let mut rewrites = Vec::new();
    for &f in fetches {
        let x = &p.fetches[f as usize];
        for (k, &(field, arg, ancestor)) in x.ctx.iter().enumerate() {
            let name = p.ctx_name(f, k);
            if variables.contains(&name) {
                continue;
            }
            let a = &s.ctx_args[&(field, x.sg)][arg as usize];
            let parents = vec![FetchNodePathSegment::Parent; depth(p, x.path) - depth(p, ancestor)];
            // an ancestor whose type doesn't set the context gives a value only when it's an
            // object of a type that does, like the executor reads it
            let sets = s
                .ctx_of
                .get(&p.path_type(ancestor))
                .is_some_and(|c| c.contains(&a.ctx));
            let mut fields_at = parents.clone();
            if !sets {
                let setters = s
                    .ctx_of
                    .iter()
                    .filter(|(_, c)| c.contains(&a.ctx))
                    .map(|(&t, _)| s.type_name(t).to_string())
                    .collect();
                fields_at.push(FetchNodePathSegment::TypenameEquals(setters));
            }
            context_rewrites(p, &a.sel, &fields_at, &parents, &name, &mut rewrites);
            variables.push(name);
        }
    }
    FetchContext::new(variables, (!rewrites.is_empty()).then_some(rewrites))
}

/// A rename to `variable` for each leaf of a context selection: its fields read from
/// `fields_at`, its `... on T` parts from `on_at`
fn context_rewrites(
    p: &plan::Plan,
    sel: &schema::KeySel,
    fields_at: &[FetchNodePathSegment],
    on_at: &[FetchNodePathSegment],
    variable: &str,
    out: &mut Vec<KeyRenamer>,
) {
    for (i, (n, sub)) in sel.fields.iter().enumerate() {
        // where the planner wrote it: under its own name, or aliased
        let args = sel.fargs.get(i).map_or("", |a| a.as_str());
        let key = if !args.is_empty() || p.is_alias(*n) {
            p.added_key(*n, args)
        } else {
            p.s.names.name(*n).to_string()
        };
        let mut path = fields_at.to_vec();
        path.push(FetchNodePathSegment::Key(key));
        if sub.fields.is_empty() && sub.on.is_empty() {
            out.push(KeyRenamer {
                path,
                rename_key_to: variable.to_string(),
            });
            continue;
        }
        context_rewrites(p, sub, &path, &path, variable, out);
    }
    for (t, sub) in &sel.on {
        let mut path = on_at.to_vec();
        path.push(FetchNodePathSegment::typename_equals_from_type(
            p.s.names.name(*t).to_string(),
        ));
        context_rewrites(p, sub, &path, &path, variable, out);
    }
}

/// Field steps from the root to the path
fn depth(p: &plan::Plan, mut at: u32) -> usize {
    let mut n = 0;
    while at != 0 {
        n += 1;
        at = p.paths.nodes[at as usize].0;
    }
    n
}

/// When the fetches run, from the planner's conditions. `None` (no plan) when they never would,
/// the router leaves such fetches out and we don't yet.
fn run_if(p: &plan::Plan, fetches: &[u32]) -> Option<Option<Vec<ConditionGroup>>> {
    let when = cond::any_of(p, fetches.iter().map(|&f| p.fetches[f as usize].root));
    let Some(chains) = when else {
        return Some(None);
    };
    let groups = chains
        .iter()
        .filter_map(|c| {
            let names = |want: bool| {
                c.iter()
                    .filter(|a| a.want == want)
                    .map(|a| a.var.to_string())
                    .collect()
            };
            ConditionGroup::new(names(true), names(false))
        })
        .collect();
    match any_of(groups) {
        Some(groups) if groups.is_empty() => None,
        run_if => Some(run_if),
    }
}

fn kind(document: &doc::Doc) -> OperationKind {
    match document.ops.first().map(|op| op.kind) {
        Some(doc::OpKind::Mutation) => OperationKind::Mutation,
        Some(doc::OpKind::Subscription) => OperationKind::Subscription,
        _ => OperationKind::Query,
    }
}

/// A fetch that sends `text`. `root` is the type it starts at, empty for an entity call.
fn fetch_node(
    id: FetchId,
    service_name: String,
    text: &str,
    root: &str,
    depends_on: FetchIdList,
    supergraph: &SupergraphState,
) -> Option<FetchNode<Planning>> {
    let document = doc::parse(text).ok()?;
    let op = document.ops.first()?;
    let variable_usages = document
        .vars(op.vars)
        .iter()
        .map(|v| v.name)
        .filter(|name| *name != "representations" && !name.starts_with("__batch_reps_"))
        .map(String::from)
        .collect::<std::collections::BTreeSet<_>>();
    let root = (!root.is_empty()).then_some(root);
    let custom_scalar_paths = custom_scalar_paths_for_document(&document, root, supergraph);
    Some(FetchNode {
        id,
        service_name,
        variable_usages: (!variable_usages.is_empty()).then_some(variable_usages),
        operation_kind: Some(kind(&document)),
        operation: SubgraphFetchOperation::from_text(text),
        custom_scalar_paths,
        requires: None,
        planner_requires: (),
        input_rewrites: None,
        output_rewrites: None,
        context: None,
        run_if: None,
        defer: None,
        depends_on,
        reuse_waits: FetchIdList::new(),
        entity_reuse: None,
    })
}

/// What the entity calls of `fetches` send: `... on T { __typename key required }` per type.
fn requires(p: &plan::Plan, fetches: &[u32]) -> Option<RequiresSelectionSet> {
    let mut parts: Vec<String> = Vec::new();
    for &f in fetches {
        let x = &p.fetches[f as usize];
        for r in &x.reps {
            let mut fields = String::new();
            push_requires(&mut fields, p, &p.s.ty(r.ty).keys[r.key as usize].sel);
            for q in &r.requiring_fields {
                fields.push(' ');
                push_requires(&mut fields, p, &p.s.requires[&(*q, x.sg)]);
            }
            for &t in r.types() {
                let part = format!("...on {}{{__typename {fields}}}", p.s.type_name(t));
                if !parts.contains(&part) {
                    parts.push(part);
                }
            }
        }
    }
    let text = format!("{{{}}}", parts.join(" "));
    let parsed = doc::parse(&text).ok()?;
    let op = parsed.ops.first()?;
    RequiresSelectionSet::from_doc(&parsed, op.set)
}

/// `sel` as the router's requires read it: `name: key` reads the response at `key` (the alias
/// the planner fetched it under) and writes `name` into the representation.
fn push_requires(out: &mut String, p: &plan::Plan, sel: &schema::KeySel) {
    let at = out.len();
    for (i, (n, sub)) in sel.fields.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let name = p.s.names.name(*n);
        let args = sel.fargs.get(i).map_or("", |a| a.as_str());
        out.push_str(name);
        if !args.is_empty() || p.is_alias(*n) {
            out.push(':');
            out.push_str(&p.added_key(*n, args));
        }
        if !sub.fields.is_empty() || !sub.on.is_empty() {
            out.push('{');
            push_requires(out, p, sub);
            out.push('}');
        }
    }
    if !sel.on.is_empty() {
        out.push_str(if out.len() == at {
            "__typename"
        } else {
            " __typename"
        });
    }
    for (t, sub) in &sel.on {
        out.push_str(" ...on ");
        out.push_str(p.s.names.name(*t));
        out.push('{');
        push_requires(out, p, sub);
        out.push('}');
    }
}

/// The response path of `at`, from the planner's path trie.
fn path(p: &plan::Plan, at: u32) -> FlattenNodePath {
    let mut segments = Vec::new();
    for (key, list, on) in p.paths.segments(at) {
        if on != schema::NONE {
            let name = p.s.type_name(on);
            segments.push(PathSegment::TypeCondition(Box::new(
                TypeCondition::from_names([name]),
            )));
        }
        segments.push(PathSegment::Field(p.key_name(key).into()));
        for _ in 0..list {
            segments.push(PathSegment::List);
        }
    }
    segments.into()
}

#[cfg(test)]
mod tests {
    use super::PlannerSchemas;
    use crate::query_planner::tests::testkit::read_supergraph_state;

    /// The operations plan fully against `supergraph`, and the plans are ones the executor takes.
    /// One test per supergraph, so each loads once and they run side by side.
    fn plans_operations(supergraph: &str, operations: &[&str]) {
        let sdl = std::fs::read_to_string(supergraph).unwrap();
        let state = read_supergraph_state(supergraph);
        let fast = PlannerSchemas::new(&sdl).unwrap();
        for operation in operations {
            let query = std::fs::read_to_string(operation).unwrap();
            let plan = fast
                .plan(&query, &state, 0)
                .unwrap_or_else(|| panic!("{operation} isn't planned"));
            let plan = plan.into_executable();
            assert!(plan.schedule().fetch_count() > 0, "{operation}");
        }
    }

    // what authorization took out is where its name starts in the text, for the actual cost
    #[test]
    fn program_lists_the_masked_fields() {
        let path = "fixture/tests/abstract-types.supergraph.graphql";
        let sdl = std::fs::read_to_string(path).unwrap();
        let fast = PlannerSchemas::new(&sdl).unwrap();
        let query = "{ products { id dimensions { size } } }";
        let deny = |ty: &str, field: Option<&str>| ty == "ProductDimension" && field.is_none();
        let program = fast
            .program(
                query,
                None,
                None,
                false,
                0,
                |_| usize::MAX,
                Some(&deny),
                &[],
                false,
                None,
            )
            .unwrap();
        assert_eq!(
            &*program.masked,
            &[query.find("dimensions").unwrap() as u32]
        );
    }

    // a @fromContext request with copies per value still carries the forwarded name
    #[test]
    fn forwarded_name_goes_on_requests_with_copies() {
        use crate::executor::execution::operation_name::OperationNameForwardConfig;
        use crate::fast_exec::{OperationRun, PreparedRequest};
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
        let fast = PlannerSchemas::new(SDL).unwrap();
        let query = "query Shop { ps { items { price } } }";
        let config = OperationNameForwardConfig::all();
        let program = fast
            .program(
                query,
                None,
                Some(("Shop", &config)),
                false,
                0,
                |_| usize::MAX,
                None,
                &[],
                false,
                None,
            )
            .unwrap();
        let mut run = OperationRun::new(&program, fast.schema(), b"{}");
        let (mut out, mut sent) = (Vec::new(), Vec::new());
        while !run.is_done() {
            out.clear();
            run.prepare_ready_requests(&mut out);
            for PreparedRequest {
                request_id: request,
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
        let fast = PlannerSchemas::new(&sdl).unwrap();
        let state = read_supergraph_state(path);
        let plan = |query| {
            fast.plan(query, &state, 0)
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
        let fast = PlannerSchemas::new(&sdl).unwrap();
        let state = read_supergraph_state(path);
        let plan = fast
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
        let fast = PlannerSchemas::new(&sdl).unwrap();
        let state = read_supergraph_state(path);
        let plan = fast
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
        let fast = PlannerSchemas::new(&sdl).unwrap();
        let state = read_supergraph_state(path);
        let plan = |query| {
            fast.plan(query, &state, 0)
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
        let fast = PlannerSchemas::new(&sdl).unwrap();
        let show = |query| {
            let plan = fast
                .exposed_plan(query, None, 0, false, None, &[], None, false, &|_| {
                    usize::MAX
                })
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

    /// How a subscription, a `@fromContext` argument and an interface object show in an
    /// exposed plan
    #[test]
    fn exposed_plan_shapes() {
        let show = |path: &str, query: &str| {
            let sdl = std::fs::read_to_string(path).unwrap();
            let fast = PlannerSchemas::new(&sdl).unwrap();
            let state = read_supergraph_state(path);
            let plan = fast.plan(query, &state, 0).unwrap();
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
            let fast = PlannerSchemas::new(&sdl).unwrap();
            let plan = fast
                .exposed_plan(query, None, 0, false, None, &[], None, false, &|_| {
                    usize::MAX
                })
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
        let fast = PlannerSchemas::new(&sdl).unwrap();
        let state = read_supergraph_state(path);
        let deferred =
            "{ topProducts { upc name ... @defer { reviews { body author { name } } } } }";
        let flat = fast.plan_with(deferred, &state, 0, true).unwrap();
        let plain = fast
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
}

/// Names each request the forwarding config picks `<name>__<fetch id>`, in its text and as
/// `operationName`. Fetch ids start at 2, as the usual pipeline counts them.
fn name_requests(
    program: &mut crate::fast_exec::ExecutionProgram,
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
        for (_, head, _) in ctx.by_type.iter_mut() {
            if let Some(named) = named_head(head, &full) {
                *head = named.into_boxed_slice();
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
    /// The planner can't plan the operation: what it ran into
    Unplannable(&'static str),
}
