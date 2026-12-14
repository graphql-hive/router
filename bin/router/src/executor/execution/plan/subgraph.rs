//! Subgraph responses: spans, errors with their paths, costs and extensions.

use super::*;

/// What request `index`'s response costs, when the actual cost is counted per subgraph
pub(super) fn response_cost(
    demand_control: &DemandControlExecutionContext,
    index: usize,
    bytes: &Bytes,
    variables: &Option<VariablesMap>,
) -> u64 {
    let CompiledActualCostPlan::BySubgraph(plans) = demand_control.actual.cost_plan.as_ref() else {
        return 0;
    };
    let Some(plan) = plans.get(&(index as u64)) else {
        return 0;
    };
    let Ok(response) = SubgraphResponse::deserialize_from_bytes(bytes.clone(), None) else {
        return 0;
    };
    estimate_actual_subgraph_response_cost_with_compiled_plan(
        plan,
        &response.data,
        variables,
        &demand_control.actual.supergraph.schemas().supergraph_state,
    )
}

/// The span of one subgraph request. Its document and identity are read from the body, only
/// when the span is on.
pub(super) fn subgraph_span(sg: &str, body: &[u8]) -> GraphQLSubgraphOperationSpan {
    let span = GraphQLSubgraphOperationSpan::without_document(sg);
    if span.is_disabled() {
        return span;
    }
    let (end, text) = body_query(body).unwrap_or_default();
    // a forwarded name comes right after the text
    let name = body
        .get(end..)
        .and_then(|rest| rest.strip_prefix(b",\"operationName\":"))
        .and_then(leading_string);
    // an anonymous query reads the same without `query`, as clients most often write it
    let text = match text.strip_prefix("query") {
        Some(rest) if rest.starts_with('{') => rest,
        _ => &text,
    };
    span.record_document(text);
    let operation_type = ["mutation", "subscription"]
        .into_iter()
        .find(|k| text.starts_with(k))
        .unwrap_or("query");
    span.record_operation_identity(GraphQLSpanOperationIdentity {
        name: name.as_deref(),
        operation_type,
        client_document_hash: &hash_minified_query(text).to_string(),
    });
    span
}

/// The JSON string `bytes` starts with
pub(super) fn leading_string(bytes: &[u8]) -> Option<String> {
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut i = 1;
    while i < bytes.len() && bytes[i] != b'"' {
        i += if bytes[i] == b'\\' { 2 } else { 1 };
    }
    sonic_rs::from_slice(bytes.get(..=i)?).ok()
}

/// The error as the client gets it: masked as configured
pub(super) fn error_json(
    mut error: GraphQLError,
    masking: Option<&ErrorMaskingRuntime>,
) -> Vec<u8> {
    if let Some(masking) = masking {
        masking.apply(&mut error);
    }
    sonic_rs::to_vec(&error).unwrap_or_default()
}

/// The parser only skips `errors`: they're read here, `None` (an invalid body) when they
/// aren't a list of errors, as the usual reader fails them. `"errors":null` is no errors.
pub(super) fn readable_errors(
    mut parsed: ParsedSubgraphBody,
    body: &[u8],
) -> Option<ParsedSubgraphBody> {
    let Some((a, b)) = parsed.errors_range else {
        return Some(parsed);
    };
    let errors =
        sonic_rs::from_slice::<Option<Vec<GraphQLError>>>(&body[a as usize..b as usize]).ok()?;
    if errors.is_none() {
        parsed.errors_range = None;
    }
    Some(parsed)
}

/// A subgraph's `errors`, as the usual pipeline reports them: its service and the path the
/// request merged at added.
#[allow(clippy::too_many_arguments)]
pub(super) fn subgraph_errors(
    run: &mut crate::fast_exec::OperationRun,
    span: &GraphQLSubgraphOperationSpan,
    errors: &[u8],
    sg: &str,
    // the request they came with
    index: u32,
    affected: Option<&str>,
    entity: Option<Ticket>,
    masking: Option<&ErrorMaskingRuntime>,
    // a path from the root (root or entity request) in a response without `@defer`: cut back
    // to what the operation selects. The `@defer` writer cuts per part.
    cut: bool,
    // a query merged in at `affected`: its paths are from the subgraph's root
    merged: bool,
) {
    let Ok(errors) = sonic_rs::from_slice::<Vec<GraphQLError>>(errors) else {
        return;
    };
    if !errors.is_empty() {
        span.record_error_count(errors.len());
        span.record_errors(|| errors.iter().map(|e| e.into()).collect());
    }
    for error in errors {
        // `_entities.<i>.…` points at the places entity `i` went, an error for each. One that
        // doesn't point at an entity has no place in the client's response: no path.
        let mapped = entity.and_then(|request| {
            let path = error.path.as_ref()?;
            let paths = target_paths(run, request, path)?;
            (!paths.is_empty()).then_some(paths)
        });
        // in a request with several aliases: the path of the alias the error is at
        let batch = entity.and_then(|request| alias_affected(run, request, error.path.as_ref()));
        let affected = batch.unwrap_or(affected);
        let Some(paths) = mapped else {
            let mut error = error;
            if entity.is_some() {
                error.path = None;
            }
            // a merged query's path goes under where it was merged. Under a list there's no
            // one place: it's dropped, and the nulls the request left are its. A type
            // condition on the way drops it too.
            if merged {
                let at = affected.filter(|at| !at.contains(['@', '|']));
                match (at, error.path.as_mut()) {
                    (Some(at), Some(path)) => {
                        let mut segments: Vec<GraphQLErrorPathSegment> = at
                            .split('.')
                            .map(|k| GraphQLErrorPathSegment::String(k.to_string()))
                            .collect();
                        segments.append(&mut path.segments);
                        path.segments = segments;
                    }
                    _ => error.path = None,
                }
            }
            // a root request's path is from the root
            let from_root = entity.is_none();
            // nowhere to put it: the nulls this request left are its
            if !from_root || error.path.is_none() {
                run.request_failed(index);
            }
            push_subgraph_error(run, error, sg, affected, masking, cut && from_root);
            continue;
        };
        for path in paths {
            let mut error = error.clone();
            error.path = Some(path);
            push_subgraph_error(run, error, sg, affected, masking, cut);
        }
    }
}

pub(super) fn push_subgraph_error(
    run: &mut crate::fast_exec::OperationRun,
    mut error: GraphQLError,
    sg: &str,
    affected: Option<&str>,
    masking: Option<&ErrorMaskingRuntime>,
    cut: bool,
) {
    if cut {
        crate::executor::projection::defer::cut_to_selection(run, &mut error);
    }
    error = error.add_subgraph_name(sg);
    if let Some(path) = affected {
        error = error.add_affected_path(path);
    }
    run.error(&error_json(error, masking));
}

/// `extensions` (a JSON object, empty for none) with `queryPlan` first
pub(super) fn with_query_plan(extensions: &mut Vec<u8>, plan: &[u8]) {
    let rest = match extensions.split_first() {
        Some((b'{', rest)) if rest != b"}" => rest.to_vec(),
        _ => Vec::new(),
    };
    extensions.clear();
    extensions.extend_from_slice(b"{\"queryPlan\":");
    extensions.extend_from_slice(plan);
    if rest.is_empty() {
        extensions.push(b'}');
    } else {
        extensions.push(b',');
        extensions.extend_from_slice(&rest);
    }
}

/// The subgraphs' `extensions`, merged as configured, as a JSON object (empty for none)
pub(super) fn merged_extensions(plan: &ExtensionsPlan, bodies: &[(Bytes, u32, u32)]) -> Vec<u8> {
    if bodies.is_empty() {
        return Vec::new();
    }
    let values: Vec<Value> = bodies
        .iter()
        .filter_map(|(body, a, b)| sonic_rs::from_slice(&body[*a as usize..*b as usize]).ok())
        .collect();
    let mut aggregator = ExtensionsAggregator::default();
    for value in &values {
        apply_subgraph_extensions(plan, value, &mut aggregator);
    }
    let mut merged = std::collections::HashMap::new();
    aggregator.merge_into(&mut merged);
    if merged.is_empty() {
        return Vec::new();
    }
    sonic_rs::to_vec(&merged).unwrap_or_default()
}

/// An entity error's path, `["_entities", i, …]`, as the places in the response entity `i` went
/// `affectedPath` of an error of entity request ticket `request` with several aliases: the
/// path of the alias the error's path starts at, when it has one. `None` with one alias: the
/// request's own is it.
pub(super) fn alias_affected<'p>(
    run: &crate::fast_exec::OperationRun<'p, '_>,
    request: Ticket,
    path: Option<&GraphQLErrorPath>,
) -> Option<Option<&'p str>> {
    let program = run.program;
    let r = &program.requests[run.request_of(request) as usize];
    let crate::fast_exec::program::RequestKind::Entities(aliases) = &r.kind else {
        return None;
    };
    if aliases.len() < 2 {
        return None;
    }
    let a = match path.and_then(|p| p.segments.first()) {
        Some(GraphQLErrorPathSegment::String(name)) => batch_alias(name),
        _ => None,
    };
    Some(a.and_then(|a| aliases.get(a)?.affected.as_deref()))
}

/// Alias `a` of `_e{a}`, or of its copy `_e{a}_{k}`
pub(super) fn batch_alias(name: &str) -> Option<usize> {
    let n = name.strip_prefix("_e")?;
    n.split('_').next()?.parse().ok()
}

pub(super) fn target_paths(
    run: &crate::fast_exec::OperationRun,
    request: Ticket,
    path: &GraphQLErrorPath,
) -> Option<Vec<GraphQLErrorPath>> {
    let [GraphQLErrorPathSegment::String(alias), GraphQLErrorPathSegment::Index(i), rest @ ..] =
        path.segments.as_slice()
    else {
        return None;
    };
    let targets = run.entity_target_paths(request, alias, *i as u32)?;
    let paths = targets
        .into_iter()
        .map(|target| {
            let mut segments: Vec<GraphQLErrorPathSegment> = target
                .into_iter()
                .map(|s| match s {
                    crate::fast_exec::PathSeg::Key(k) => {
                        GraphQLErrorPathSegment::String(k.to_string())
                    }
                    crate::fast_exec::PathSeg::Index(i) => GraphQLErrorPathSegment::Index(i),
                })
                .collect();
            segments.extend_from_slice(rest);
            GraphQLErrorPath { segments }
        })
        .collect();
    Some(paths)
}
