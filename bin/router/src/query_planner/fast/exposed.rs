//! The query plan shown to clients and plugins, built from a plan: fetch, flatten, defer and condition nodes.

use super::*;

/// Puts the program's entity reuse on the plan nodes: `entityReuse` on each fetch or batch alias
/// that copies, and the requests it copies from in `depends_on`
pub(super) fn show_reuse(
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
pub(super) fn entity_reuse(
    d: &crate::fast_exec::program::DescribedReuse,
) -> Result<EntityReuse, String> {
    let sources = d
        .sources
        .iter()
        .map(|steps| {
            let mut segments = Vec::new();
            for step in steps {
                if let Some(on) = &step.on {
                    segments.push(PathSegment::TypeCondition(Box::new(
                        TypeCondition::from_names([&**on]),
                    )));
                }
                segments.push(PathSegment::Field(step.response_key.clone()));
                for _ in 0..step.list_depth {
                    segments.push(PathSegment::List);
                }
            }
            segments.into()
        })
        .collect();
    let mut text = format!("{{...on {}{{", d.ty);
    for (i, field) in d.copy.iter().enumerate() {
        if i > 0 {
            text.push(' ');
        }
        if field.response_key != field.field_name {
            text.push_str(&field.response_key);
            text.push(':');
        }
        text.push_str(&field.field_name);
    }
    text.push_str("}}");
    let bad = || format!("entity reuse copies an unreadable selection: {text}");
    let parsed = doc::parse(&text).map_err(|_| bad())?;
    let op = parsed.ops.first().ok_or_else(bad)?;
    let copy = RequiresSelectionSet::from_doc(&parsed, op.set).ok_or_else(bad)?;
    Ok(EntityReuse { sources, copy })
}

/// The router's plan nodes for the planner's `p` and its `requests`
pub(super) fn plan_nodes(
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
            run_if(p, &[f]) != RunWhen::Never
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
                if !runs[j] {
                    continue;
                }
                let j = id(j as u32);
                if earlier.wave < r.wave && !depends_on.contains(&j) {
                    depends_on.push(j);
                }
            }
        }

        let service_name = s.sg_names[r.sg as usize].to_string();
        let node = if !r.entity {
            let parsed = doc::parse_printed(&r.text).map_err(|_| UNREADABLE)?;
            let root = supergraph.expect_root_type_name(Some(&kind(&parsed)));
            let mut fetch = fetch_node(
                id(i),
                service_name,
                &r.text,
                root,
                &[],
                depends_on,
                supergraph,
            )
            .ok_or(UNREADABLE)?;
            fetch.run_if = fetch_run_if(p, &r.aliases[0].fetches);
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
            let own = [p.reps_name().into_owned()];
            let mut fetch = fetch_node(
                id(i),
                service_name,
                &r.text,
                "",
                &own,
                depends_on,
                supergraph,
            )
            .ok_or(UNREADABLE)?;
            fetch.requires = Some(requires(p, &r.aliases[0].fetches).ok_or(REQUIRES)?);
            fetch.run_if = fetch_run_if(p, &r.aliases[0].fetches);
            fetch.input_rewrites = input_rewrites(p, &r.aliases[0].fetches);
            fetch.context = context(p, &r.aliases[0].fetches);
            PlanNode::Flatten(FlattenNode {
                path: path(p, first.path),
                node: Box::new(PlanNode::Fetch(Box::new(fetch))),
            })
        } else {
            // one alias at several paths is written as a single `_entities` call
            let text = if r.aliases.len() == 1 {
                as_batch(r, &p.reps_name(), &p.batch_reps_name(0)).ok_or(UNREADABLE)?
            } else {
                r.text.clone()
            };
            let own: Vec<String> = (0..r.aliases.len()).map(|a| p.batch_reps_name(a)).collect();
            let fetch = fetch_node(id(i), service_name, &text, "", &own, depends_on, supergraph)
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
                let run_if = match run_if(p, &alias.fetches) {
                    RunWhen::Always => None,
                    RunWhen::Never => Some(Vec::new()),
                    RunWhen::AnyOf(groups) => Some(groups),
                };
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

/// Marks the fetch `node` runs as one for the deferred part `id`
pub(super) fn set_defer(node: &mut PlanNode<Planning>, id: DeferId) {
    match node {
        PlanNode::Fetch(fetch) => fetch.defer = Some(id),
        PlanNode::BatchFetch(batch) => batch.defer = Some(id),
        PlanNode::Flatten(flatten) => set_defer(&mut flatten.node, id),
        _ => {}
    }
}

/// The planner's `@defer` blocks as the exposed plan shows them: where each one is, its label,
/// and what the primary part and each block deliver
pub(super) fn defer_layout(p: &plan::Plan) -> DeferLayout {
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

/// The directives of a deferred fragment, packed as the planner keeps it
pub(super) fn frag_dirs(op: &op::Op, frag: u32) -> op::Span {
    plan::FragRef::unpack(frag).dirs(op)
}

pub(super) fn frag_set(op: &op::Op, frag: u32) -> u32 {
    plan::FragRef::unpack(frag).set(op)
}

/// The client's selection `set` as written, `{ a b { c } }`, without the deferred fragments
/// in `deferred`. `None` when nothing is left.
pub(super) fn subselection(op: &op::Op, set: u32, deferred: &[u32]) -> Option<String> {
    let mut out = String::new();
    write_set(op, set, deferred, &mut out);
    (!out.is_empty()).then(|| out.trim_start().to_string())
}

/// Gives back whether it wrote anything: everything in it can be deferred
pub(super) fn write_set(op: &op::Op, set: u32, deferred: &[u32], out: &mut String) -> bool {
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
                // a field whose whole selection is deferred isn't here at all
                if !write_set(op, f.set, deferred, &mut body) && !op.set(f.set).is_empty() {
                    body.truncate(at);
                }
            }
            op::Sel::Inline(i) if deferred.contains(&plan::FragRef::Inline(i).pack()) => {
                body.truncate(at)
            }
            op::Sel::Inline(i) => {
                let inline = &op.inlines[i as usize];
                body.push_str("...");
                if let Some(cond) = inline.cond {
                    body.push_str(" on ");
                    body.push_str(op.text(cond));
                }
                write_dirs(op, inline.dirs, &mut body);
                if !write_set(op, inline.set, deferred, &mut body) {
                    body.truncate(at);
                }
            }
            op::Sel::Spread(i) if deferred.contains(&plan::FragRef::Spread(i).pack()) => {
                body.truncate(at)
            }
            op::Sel::Spread(i) => {
                let spread = &op.spreads[i as usize];
                let frag = &op.frags[spread.frag as usize];
                body.push_str("... on ");
                body.push_str(op.text(frag.cond));
                write_dirs(op, spread.dirs, &mut body);
                if !write_set(op, frag.set, deferred, &mut body) {
                    body.truncate(at);
                }
            }
        }
    }
    if body.is_empty() {
        return false;
    }
    out.push_str(" {");
    out.push_str(&body);
    out.push_str(" }");
    true
}

/// Arguments as written, one space after each `:` (outside strings), like plans print them
pub(super) fn push_args(out: &mut String, args: &str) {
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
pub(super) fn write_dirs(op: &op::Op, dirs: op::Span, out: &mut String) {
    let text = op.text(dirs).trim();
    if crate::query_planner::planner::print::has_defer(text) {
        return out.push_str(&crate::query_planner::planner::print::no_defer(text));
    }
    if text.is_empty() {
        return;
    }
    out.push(' ');
    push_min(out, text);
}

/// A representation of an interface object goes out as the interface: the subgraph only
/// knows that type
pub(super) fn input_rewrites(p: &plan::Plan, fetches: &[u32]) -> Option<Vec<FetchRewrite>> {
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
pub(super) fn context(p: &plan::Plan, fetches: &[u32]) -> Option<Box<FetchContext>> {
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
            let parents =
                vec![FetchNodePathSegment::Parent; p.paths.depth(x.path) - p.paths.depth(ancestor)];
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
pub(super) fn context_rewrites(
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

/// The text of `r`, a request with one `_entities` call that reads `$own`, with the call named
/// `_e0` and reading `$reps`. By position: a string in the text can hold the same words.
fn as_batch(r: &print::Request, own: &str, reps: &str) -> Option<String> {
    let (variables, body) = r.text.split_at(r.body_at as usize);
    let variables = variables.strip_prefix(&format!("query(${own}:"))?;
    let body = body.strip_prefix(&format!("{{_entities(representations:${own})"))?;
    Some(format!(
        "query(${reps}:{variables}{{_e0:_entities(representations:${reps}){body}"
    ))
}

/// When the fetches run, from the planner's conditions.
pub(super) fn run_if(p: &plan::Plan, fetches: &[u32]) -> RunWhen<Vec<ConditionGroup>> {
    let chains = match cond::any_of(p, fetches.iter().map(|&f| p.fetches[f as usize].root)) {
        RunWhen::Always => return RunWhen::Always,
        RunWhen::Never => Vec::new(),
        RunWhen::AnyOf(chains) => chains,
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
        None => RunWhen::Always,
        Some(groups) if groups.is_empty() => RunWhen::Never,
        Some(groups) => RunWhen::AnyOf(groups),
    }
}

/// `FetchNode::run_if` of a request, from its first alias. A request in the plan runs because
/// one of its fetches does, so `Never` for the first alias leaves the node without a condition.
fn fetch_run_if(p: &plan::Plan, fetches: &[u32]) -> Option<Vec<ConditionGroup>> {
    match run_if(p, fetches) {
        RunWhen::AnyOf(groups) => Some(groups),
        RunWhen::Always | RunWhen::Never => None,
    }
}

pub(super) fn kind(document: &doc::Doc) -> OperationKind {
    match document.ops.first().map(|op| op.kind) {
        Some(doc::OpKind::Mutation) => OperationKind::Mutation,
        Some(doc::OpKind::Subscription) => OperationKind::Subscription,
        _ => OperationKind::Query,
    }
}

/// A fetch that sends `text`. `root` is the type it starts at, empty for an entity call.
/// `own` are the router's variables (representations), left out of the variable usages.
pub(super) fn fetch_node(
    id: FetchId,
    service_name: String,
    text: &str,
    root: &str,
    own: &[String],
    depends_on: FetchIdList,
    supergraph: &SupergraphState,
) -> Option<FetchNode<Planning>> {
    let document = doc::parse_printed(text).ok()?;
    let op = document.ops.first()?;
    let variable_usages = document
        .vars(op.vars)
        .iter()
        .map(|v| v.name)
        .filter(|name| !own.iter().any(|o| o == name))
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
pub(super) fn requires(p: &plan::Plan, fetches: &[u32]) -> Option<RequiresSelectionSet> {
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
    // our own text: a deep key nests past what a client's text may
    let parsed = doc::parse_printed(&text).ok()?;
    let op = parsed.ops.first()?;
    RequiresSelectionSet::from_doc(&parsed, op.set)
}

/// `sel` as the router's requires read it: `name: key` reads the response at `key` (the alias
/// the planner fetched it under) and writes `name` into the representation.
pub(super) fn push_requires(out: &mut String, p: &plan::Plan, sel: &schema::KeySel) {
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
pub(super) fn path(p: &plan::Plan, at: u32) -> FlattenNodePath {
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
