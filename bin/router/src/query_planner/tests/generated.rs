//! Random operations, from `bin/differential`'s generator, planned against every fixture
//! supergraph. Planning shouldn't panic or fail, the debug checks have to hold, and two planners
//! built from the same supergraph give the same plan. Two planners, not one planner twice: each
//! `HashMap` gets its own seed, so only a second planner catches plans that depend on it. A failing operation is written to `tests/generated/`, add it as a
//! regular test.
//!
//! Two errors are left alone: the walker finding no path on the fixtures in `WALKER_FAILS_ON`,
//! which is search and not the fetch layer, and an empty plan, when every field is skipped.
//!
//! `QP_GENERATED_OPS` sets how many operations per supergraph, 10 by default; set it to 200 for
//! a larger investigation run, with `QP_GENERATED_ONLY` to only plan the fixtures whose path has
//! that text. `QP_GENERATED_SHAPES` sets how many shapes, 20 by default.
//!
//! The fixtures are split across `CHUNKS` tests, so nextest runs them in parallel. One test for
//! all of them got slow enough to hit the CI timeout.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};

use graphql_differential::{GeneratorConfig, QueryGenerator};
use graphql_tools::validation::{rules::default_rules_validation_plan, validate::validate};

use crate::query_planner::{
    ast::normalization::normalize_operation,
    consumer_schema::{
        prune_inacessible::PruneInaccessible, strip_schema_internals::StripSchemaInternals,
        ConsumerSchema,
    },
    graph::edge::PlannerOverrideContext,
    planner::{
        plan_nodes::{PlanNode, Planning},
        Planner,
    },
    state::supergraph_state::{SubgraphName, SupergraphDefinition, SupergraphState},
    utils::{
        cancellation::CancellationToken,
        parsing::{parse_operation, parse_schema},
    },
};

/// Fixtures where a tie between subgraphs changes which fields a fetch asks for, both plans
/// right: an entity call goes in at another level. On any other one the reversed names have to
/// give the same fetches. Only as many fetches here: the fields move to another level with the
/// entity call, and the key fields come and go with it, so there's nothing to line them up by.
const TIES_CHANGE_FETCHES_ON: &[&str] = &[
    // the entity call for `@provides` goes in at `media` or at `animals`, both complete (#47)
    "provides-on-interface.supergraph",
    // the same, with `__typename` provided (#47)
    "provides-typename-interface.supergraph",
];

/// Fixtures where a tie between subgraphs moves a condition to another fragment: under a
/// narrowed `media`, a writes `... on Media @include(if: $v)` as `... on Book @include(if: $v)`,
/// b as it is. The reversed names have to give as many fetches reading the same fields, see
/// `fields_read` (#57, #58, #60).
const TIES_MOVE_CONDITIONS_ON: &[&str] = &[
    "narrowed-no-interface-keyed.supergraph",
    "narrowed-no-interface-keyless.supergraph",
    "narrowed-sub-no-outer.supergraph",
    "narrowed-sub-no-outer-keyed.supergraph",
    // the same once the label lets a override b: a and c tie
    "narrowed-override.supergraph",
    // the same with a union: a has it, b doesn't and writes the condition on `Book`
    "union-field-narrowed-wide-first.supergraph",
];

/// Fixtures where the walker finding no path is expected: search, not the fetch layer. On any
/// other one it fails the test.
const WALKER_FAILS_ON: &[&str] = &[
    // `@fromContext` fields no operation can satisfy, `context.rs` asserts the errors (#44)
    "context-edge-cases.supergraph",
    // the gateway audit's shareable interface field its types resolve differently (#45)
    "corrupted-supergraph-node-id.supergraph",
];

fn fixtures() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixture");
    let mut found: Vec<PathBuf> = ["tests", "issues"]
        .iter()
        .flat_map(|dir| std::fs::read_dir(root.join(dir)).expect("fixture dir"))
        .map(|entry| entry.expect("fixture").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "graphql"))
        .collect();
    found.sort();
    found
}

/// Plans `operation`, or says why it couldn't. A plan with a fetch that names a type its
/// subgraph doesn't have is an error too.
pub(super) fn plan(planner: &Planner, operation: &str) -> Result<String, String> {
    let document = parse_operation(operation);
    let normalized = normalize_operation(planner.supergraph(), &document, None)
        .map_err(|err| format!("normalization: {err}"))?;
    let plan = planner
        .plan_from_normalized_operation(
            normalized.executable_operation(),
            PlannerOverrideContext::default(),
            &CancellationToken::new(),
        )
        .map_err(|err| format!("planning: {err}"))?;
    let mut lacking = vec![];
    if let Some(node) = plan.node() {
        types_the_subgraph_lacks(planner.supergraph(), node, &mut lacking);
    }
    if !lacking.is_empty() {
        return Err(format!(
            "fetches name types their subgraph doesn't have: {}\n{plan}",
            lacking.join(", ")
        ));
    }
    Ok(plan.to_string())
}

/// The types the operations of `node`'s fetches name in a fragment, `...on Media` or
/// `fragment a on Media`, that the subgraph the fetch goes to doesn't have, as `a: Media`.
fn types_the_subgraph_lacks(
    supergraph: &SupergraphState,
    node: &PlanNode<Planning>,
    lacking: &mut Vec<String>,
) {
    let mut check = |subgraph: &str, operation: String| {
        let Some(state) = supergraph
            .subgraphs_state
            .get(&SubgraphName(subgraph.to_string()))
        else {
            return;
        };
        // an inline fragment prints as `...on Media`, a named one as `fragment a on Media`
        for (at, _) in operation.match_indices("on ") {
            let before = &operation[..at];
            if !(before.ends_with(' ') || before.ends_with("...")) {
                continue;
            }
            let rest = &operation[at + 3..];
            let type_name = rest
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .next()
                .unwrap_or(rest);
            if !state.definitions.contains_key(type_name) {
                lacking.push(format!("{subgraph}: {type_name}"));
            }
        }
    };
    match node {
        PlanNode::Fetch(fetch) => check(&fetch.service_name, fetch.operation.document.to_string()),
        PlanNode::BatchFetch(fetch) => {
            check(&fetch.service_name, fetch.operation.document.to_string())
        }
        PlanNode::Subscription(subscription) => check(
            &subscription.primary.service_name,
            subscription.primary.operation.document.to_string(),
        ),
        PlanNode::Flatten(flatten) => types_the_subgraph_lacks(supergraph, &flatten.node, lacking),
        PlanNode::Sequence(sequence) => sequence
            .nodes
            .iter()
            .for_each(|node| types_the_subgraph_lacks(supergraph, node, lacking)),
        PlanNode::Parallel(parallel) => parallel
            .nodes
            .iter()
            .for_each(|node| types_the_subgraph_lacks(supergraph, node, lacking)),
        // plans of generated operations have no `@defer`
        PlanNode::Defer(_) => {}
    }
}

macro_rules! chunks {
    ($($name:ident = $chunk:literal),* $(,)?) => {
        const CHUNKS: usize = [$(stringify!($name)),*].len();

        $(#[test] fn $name() { generated_operations_plan($chunk) })*
    };
}

// Chunking allows to run generated operations in parallel.
chunks!(
    chunk_0 = 0,
    chunk_1 = 1,
    chunk_2 = 2,
    chunk_3 = 3,
    chunk_4 = 4,
    chunk_5 = 5,
    chunk_6 = 6,
    chunk_7 = 7
);

/// Plans generated operations against every `CHUNKS`th fixture, starting at `chunk`.
fn generated_operations_plan(chunk: usize) {
    let ops: u64 = std::env::var("QP_GENERATED_OPS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(10);
    let config = GeneratorConfig {
        max_depth: 6,
        max_width: 6,
        ..GeneratorConfig::default()
    };
    let rules = default_rules_validation_plan();
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/query_planner/tests/generated");
    let mut failures = Vec::new();
    let (mut planned, mut left_alone) = (0, 0);

    let shape_limit: usize = std::env::var("QP_GENERATED_SHAPES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(20);
    let mut shaped = 0;

    let only = std::env::var("QP_GENERATED_ONLY").unwrap_or_default();
    for fixture in fixtures()
        .into_iter()
        .filter(|fixture| fixture.to_string_lossy().contains(&only))
        .skip(chunk)
        .step_by(CHUNKS)
    {
        let name = fixture.file_stem().unwrap().to_string_lossy().to_string();
        let sdl = std::fs::read_to_string(&fixture).unwrap();
        let supergraph = parse_schema(&sdl);
        let Ok(planner) = Planner::new_from_supergraph(&supergraph, Default::default()) else {
            continue;
        };
        let other_planner = Planner::new_from_supergraph(&supergraph, Default::default()).unwrap();
        // The generator doesn't always make valid operations, and the router refuses those.
        // Validate against the client-visible schema, with built-in scalars and directives.
        let api =
            StripSchemaInternals::strip_schema_internals(&PruneInaccessible::prune(&supergraph));
        let schema = ConsumerSchema::new_from_supergraph(&supergraph, false, false);
        for seed in 0..ops {
            let case = QueryGenerator::new(&api, seed, config.clone()).generate();
            if !validate(&schema.document, &parse_operation(&case.document), &rules).is_empty() {
                continue;
            }
            planned += 1;
            let result = catch_unwind(AssertUnwindSafe(|| {
                let first = plan(&planner, &case.document)?;
                let second = plan(&other_planner, &case.document)?;
                if first != second {
                    return Err(format!("two planners, two plans:\n{first}\n{second}"));
                }
                Ok(())
            }));
            let error = match result {
                Ok(Ok(())) => continue,
                Ok(Err(error))
                    if (error.contains("walker failed to locate path")
                        && WALKER_FAILS_ON.contains(&name.as_str()))
                        || error.ends_with("Failed to build a plan") =>
                {
                    left_alone += 1;
                    continue;
                }
                Ok(Err(error)) => error,
                Err(panic) => format!(
                    "panic: {}",
                    panic
                        .downcast_ref::<String>()
                        .map(String::as_str)
                        .or_else(|| panic.downcast_ref::<&str>().copied())
                        .unwrap_or("?")
                ),
            };
            std::fs::create_dir_all(&out).unwrap();
            let file = out.join(format!("{name}-{seed}.graphql"));
            std::fs::write(&file, &case.document).unwrap();
            failures.push(format!("{}: {error}", file.display()));
        }

        // The shapes, each in every order of its fragments, and once more with the subgraphs
        // renamed so they sort the other way. Neither changes what's fetched.
        let (reversed_sdl, renamed, subgraphs) = with_subgraphs_reversed(&sdl);
        if renamed.len() != subgraphs {
            failures.push(format!(
                "{name}: renamed {} of {subgraphs} subgraphs",
                renamed.len()
            ));
        }
        let reversed =
            Planner::new_from_supergraph(&parse_schema(&reversed_sdl), Default::default()).ok();
        // the limit counts the shapes that pass validation
        // the object types a client can see
        let visible: std::collections::HashSet<&str> = api
            .definitions
            .iter()
            .filter_map(|definition| match definition {
                graphql_tools::parser::schema::Definition::TypeDefinition(
                    graphql_tools::parser::schema::TypeDefinition::Object(object),
                ) => Some(object.name.as_str()),
                _ => None,
            })
            .collect();
        let candidates = shapes(planner.supergraph(), &visible, shape_limit * 5);
        let mut shaped_here = 0;
        for (index, orders) in candidates.iter().enumerate() {
            if shaped_here == shape_limit {
                break;
            }
            if !validate(&schema.document, &parse_operation(&orders[0]), &rules).is_empty() {
                continue;
            }
            shaped += 1;
            shaped_here += 1;
            let result = catch_unwind(AssertUnwindSafe(|| {
                let first = plan(&planner, &orders[0])?;
                for other in &orders[1..] {
                    let plan = plan(&planner, other)?;
                    if fetched(&plan) != fetched(&first) {
                        return Err(format!(
                            "fragment order changes what's fetched:\n{}\n{first}\n{other}\n{plan}",
                            orders[0]
                        ));
                    }
                }
                // A tie between two subgraphs goes to the first by name, so a fetch can go to
                // another one. What each fetch asks for stays the same.
                if let Some(reversed) = &reversed {
                    let plan = names_back(&plan(reversed, &orders[0])?, &renamed);
                    if !same_fetches(&name, &plan, &first) {
                        return Err(format!(
                            "subgraph names change what's fetched:\n{}\n{first}\n{plan}",
                            orders[0]
                        ));
                    }
                }
                Ok(())
            }));
            let error = match result {
                Ok(Ok(())) => continue,
                Ok(Err(error)) if error.ends_with("Failed to build a plan") => {
                    left_alone += 1;
                    continue;
                }
                Ok(Err(error)) => error,
                Err(panic) => format!(
                    "panic: {}",
                    panic
                        .downcast_ref::<String>()
                        .map(String::as_str)
                        .or_else(|| panic.downcast_ref::<&str>().copied())
                        .unwrap_or("?")
                ),
            };
            std::fs::create_dir_all(&out).unwrap();
            let file = out.join(format!("{name}-shape-{index}.graphql"));
            std::fs::write(&file, &orders[0]).unwrap();
            failures.push(format!("{}: {error}", file.display()));
        }
        if !candidates.is_empty() && shaped_here == 0 {
            failures.push(format!(
                "{name}: none of {} shapes passed validation",
                candidates.len()
            ));
        }
    }

    eprintln!("planned {planned} operations and {shaped} shapes, left {left_alone} errors alone");
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// Operations with the same selection under fragments on two or three types of an abstract
/// field: the shape fragment grouping plans once. One `Vec` per operation, holding it in every
/// order of its fragments. With and without `__typename`, under a conditional `... on Abstract`,
/// and one level down, through a field the types share that returns an abstract type again.
fn shapes(
    state: &SupergraphState,
    visible: &std::collections::HashSet<&str>,
    limit: usize,
) -> Vec<Vec<String>> {
    let fields = |type_name: &str| {
        let mut fields: Vec<_> = state
            .definitions
            .get(type_name)
            .map(|definition| definition.fields().values().collect())
            .unwrap_or_default();
        fields.retain(|field| {
            !field.inaccessible
                && !field.name.starts_with("__")
                && field
                    .argument_types
                    .values()
                    .all(|argument| !argument.is_non_null())
        });
        fields.sort_by(|a, b| a.name.cmp(&b.name));
        fields
    };
    let is_leaf = |type_name: &str| {
        state.is_scalar_type(type_name)
            || matches!(
                state.definitions.get(type_name),
                Some(SupergraphDefinition::Enum(_))
            )
    };
    let possible = |type_name: &str| -> Vec<&str> {
        let mut types: Vec<&str> = state
            .all_possible_types(type_name)
            .map(|types| {
                types
                    .iter()
                    .map(String::as_str)
                    .filter(|name| visible.contains(name))
                    .collect()
            })
            .unwrap_or_default();
        types.sort();
        types.truncate(4);
        types
    };
    // fields every one of `types` has, with the same type
    let shared = |types: &[&str]| {
        let first = fields(types[0]);
        first
            .into_iter()
            .filter(|field| {
                types[1..].iter().all(|other| {
                    fields(other)
                        .iter()
                        .any(|f| f.name == field.name && f.field_type == field.field_type)
                })
            })
            .collect::<Vec<_>>()
    };
    // the fragments, in every order
    let permutations = |fragments: Vec<String>| -> Vec<Vec<String>> {
        let mut all = vec![];
        permute(
            &mut (0..fragments.len()).collect::<Vec<_>>(),
            0,
            &mut |order| {
                all.push(order.iter().map(|&i| fragments[i].clone()).collect());
            },
        );
        all
    };
    // `... on A { selection }` for each type, in every order
    let orders = |types: &[&str], selection: &str| -> Vec<Vec<String>> {
        permutations(
            types
                .iter()
                .map(|type_name| format!("... on {type_name} {{ {selection} }}"))
                .collect(),
        )
    };
    // a leaf of `type_name` that isn't `but`, its own when it has one
    let own_leaf = |type_name: &str, but: &[&str]| -> Option<String> {
        fields(type_name)
            .into_iter()
            .find(|field| {
                is_leaf(field.field_type.inner_type()) && !but.contains(&field.name.as_str())
            })
            .map(|field| field.name.clone())
    };
    // the leaves of the shared fields, or one shared field down to another abstract type
    let selections = |types: &[&str]| -> Vec<String> {
        let common = shared(types);
        let leaves: Vec<&str> = common
            .iter()
            .filter(|field| is_leaf(field.field_type.inner_type()))
            .map(|field| field.name.as_str())
            .take(2)
            .collect();
        let mut selections = vec![];
        if !leaves.is_empty() {
            selections.push(leaves.join(" "));
        }
        for field in common
            .iter()
            .filter(|field| !is_leaf(field.field_type.inner_type()))
        {
            let inner = possible(field.field_type.inner_type());
            if inner.len() < 2 {
                continue;
            }
            let Some(leaf) = shared(&inner[..2])
                .into_iter()
                .find(|f| is_leaf(f.field_type.inner_type()))
            else {
                continue;
            };
            selections.push(format!(
                "{} {{ ... on {} {{ {} }} ... on {} {{ {} }} }}",
                field.name, inner[0], leaf.name, inner[1], leaf.name
            ));
            break;
        }
        selections
    };

    let mut found: Vec<Vec<String>> = vec![];
    let mut queue = std::collections::VecDeque::from([(state.query_type.clone(), vec![])]);
    let mut visited = std::collections::HashSet::from([state.query_type.clone()]);
    while let Some((type_name, trail)) = queue.pop_front() {
        if found.len() >= limit {
            break;
        }
        let wrap = |inner: String| {
            trail
                .iter()
                .rev()
                .fold(inner, |acc, step: &String| format!("{step} {{ {acc} }}"))
        };
        for field in fields(&type_name) {
            let named = field.field_type.inner_type();
            if is_leaf(named) {
                continue;
            }
            let types = possible(named);
            if types.len() >= 2 {
                let mut groups: Vec<Vec<&str>> = vec![types[..2].to_vec()];
                if types.len() >= 3 {
                    groups.push(types[..3].to_vec());
                }
                for group in groups {
                    for selection in selections(&group) {
                        let all = orders(&group, &selection);
                        let shape = |make: &dyn Fn(&str) -> String| -> Vec<String> {
                            all.iter().map(|order| make(&order.join(" "))).collect()
                        };
                        let name = &field.name;
                        found.push(shape(&|f| {
                            format!("{{ {} }}", wrap(format!("{name} {{ {f} }}")))
                        }));
                        found.push(shape(&|f| {
                            format!("{{ {} }}", wrap(format!("{name} {{ __typename {f} }}")))
                        }));
                        found.push(shape(&|f| {
                            format!(
                                "query($v: Boolean!) {{ {} }}",
                                wrap(format!(
                                    "{name} {{ ... on {named} @include(if: $v) {{ __typename {f} }} }}"
                                ))
                            )
                        }));
                        // a condition on one of the object fragments
                        let mut conditional = vec![format!(
                            "... on {} @include(if: $v) {{ {selection} }}",
                            group[0]
                        )];
                        conditional.extend(
                            group[1..]
                                .iter()
                                .map(|type_name| format!("... on {type_name} {{ {selection} }}")),
                        );
                        found.push(
                            permutations(conditional)
                                .iter()
                                .map(|order| {
                                    format!(
                                        "query($v: Boolean!) {{ {} }}",
                                        wrap(format!("{name} {{ {} }}", order.join(" ")))
                                    )
                                })
                                .collect(),
                        );
                    }
                    // a field of the interface beside fragments that select other fields each
                    if let Some(on_interface) = own_leaf(named, &[]) {
                        let fragments: Option<Vec<String>> = group
                            .iter()
                            .map(|type_name| {
                                own_leaf(type_name, &[on_interface.as_str()])
                                    .map(|leaf| format!("... on {type_name} {{ {leaf} }}"))
                            })
                            .collect();
                        if let Some(fragments) = fragments {
                            let name = &field.name;
                            found.push(
                                permutations(fragments)
                                    .iter()
                                    .map(|order| {
                                        format!(
                                            "{{ {} }}",
                                            wrap(format!(
                                                "{name} {{ {on_interface} {} }}",
                                                order.join(" ")
                                            ))
                                        )
                                    })
                                    .collect(),
                            );
                        }
                    }
                }
            }
            if trail.len() < 3 && visited.insert(named.to_string()) {
                let mut next = trail.clone();
                next.push(field.name.clone());
                queue.push_back((named.to_string(), next));
            }
        }
    }
    found.truncate(limit);
    found
}

fn permute(items: &mut Vec<usize>, k: usize, visit: &mut dyn FnMut(&[usize])) {
    if k == items.len() {
        visit(items);
        return;
    }
    for i in k..items.len() {
        items.swap(k, i);
        permute(items, k + 1, visit);
        items.swap(k, i);
    }
}

/// Whether two plans of the same operation on `fixture` fetch the same, see
/// `TIES_CHANGE_FETCHES_ON` and `TIES_MOVE_CONDITIONS_ON`.
pub(super) fn same_fetches(fixture: &str, plan: &str, other: &str) -> bool {
    if TIES_CHANGE_FETCHES_ON.contains(&fixture) {
        fetches(plan) == fetches(other)
    } else if TIES_MOVE_CONDITIONS_ON.contains(&fixture) {
        fetches(plan) == fetches(other) && fields_read(plan) == fields_read(other)
    } else {
        fetched(plan) == fetched(other)
    }
}

/// The fields `plan`'s fetches read, each with the fields above it, `media.id`, without
/// fragments or conditions. A fragment pulled out of a fetch starts from its own type.
fn fields_read(plan: &str) -> std::collections::BTreeSet<String> {
    let mut read = std::collections::BTreeSet::new();
    for body in fetch_bodies(plan) {
        let mut above: Vec<Option<&str>> = vec![];
        for line in body {
            if line.starts_with('}') {
                above.pop();
                if line.ends_with('{') {
                    above.push(None);
                }
                continue;
            }
            // `id @skip(if: $v)` is `id`, `media {` is `media`
            let field = line.trim_end_matches('{').trim_end();
            let field = field.split(" @").next().unwrap_or(field);
            let scope = ["...", "query", "mutation", "subscription", "fragment"]
                .iter()
                .any(|start| field.starts_with(start))
                || field.is_empty();
            if line.ends_with('{') {
                above.push((!scope).then_some(field));
            } else if !scope {
                let path: Vec<&str> = above.iter().flatten().copied().chain([field]).collect();
                read.insert(path.join("."));
            }
        }
    }
    read
}

/// The lines of each fetch of `plan`, trimmed, without the line that opens it.
fn fetch_bodies(plan: &str) -> Vec<Vec<&str>> {
    let lines: Vec<&str> = plan.lines().collect();
    let mut bodies = vec![];
    let mut at = 0;
    while at < lines.len() {
        let line = lines[at];
        let trimmed = line.trim_start();
        at += 1;
        if !(trimmed.starts_with("Fetch(") || trimmed.starts_with("BatchFetch(")) {
            continue;
        }
        let indent = line.len() - trimmed.len();
        let mut body = vec![];
        while at < lines.len() {
            let line = lines[at];
            let trimmed = line.trim_start();
            if line.len() - trimmed.len() == indent && trimmed.starts_with('}') {
                break;
            }
            body.push(trimmed);
            at += 1;
        }
        bodies.push(body);
    }
    bodies
}

/// What each fetch of `plan` asks for: its lines, sorted, without the subgraph it goes to or the
/// names of its fragments, and the fetches sorted. The same fetches in another order, with their
/// fields in another order, or going to another subgraph, compare equal. A field that moves from
/// one fetch to another doesn't.
pub(super) fn fetched(plan: &str) -> Vec<Vec<String>> {
    let mut fetches: Vec<Vec<String>> = fetch_bodies(plan)
        .into_iter()
        .map(|body| {
            let mut body: Vec<String> = body
                .into_iter()
                .map(|trimmed| {
                    // fragment names follow the order fragments are written in
                    let trimmed = if trimmed.starts_with("...") && !trimmed.starts_with("... on") {
                        "..."
                    } else if let Some(rest) = trimmed.strip_prefix("fragment ") {
                        rest.split_once(' ').map_or(trimmed, |(_, on)| on)
                    } else {
                        trimmed
                    };
                    // and so do the entity calls of a batch, and which of two fields whose types
                    // differ between subgraphs gets an alias
                    let trimmed = match trimmed.split_once(": ") {
                        Some((alias, field)) if alias.starts_with("_internal_qp_alias_") => field,
                        _ => trimmed,
                    };
                    numbers_out(trimmed)
                })
                .collect();
            body.sort();
            body
        })
        .collect();
    fetches.sort();
    fetches
}

/// How many requests `plan` makes to subgraphs.
fn fetches(plan: &str) -> usize {
    plan.lines()
        .map(str::trim_start)
        .filter(|line| line.starts_with("Fetch(") || line.starts_with("BatchFetch("))
        .count()
}

/// `line` without the numbers of a batch's entity calls, `_e0` and `$__batch_reps_0`.
fn numbers_out(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = ["_e", "$__batch_reps_"]
        .iter()
        .filter_map(|marker| rest.find(marker).map(|at| (at, marker.len())))
        .min()
        .map(|(at, len)| at + len)
    {
        out.push_str(&rest[..at]);
        rest = rest[at..].trim_start_matches(|c: char| c.is_ascii_digit());
    }
    out.push_str(rest);
    out
}

/// `supergraph` with its subgraphs renamed so their names sort the other way, the map back from a
/// new name to the old one, and how many subgraphs it has. `@join__graph(...)` can be written over
/// several lines.
pub(super) fn with_subgraphs_reversed(supergraph: &str) -> (String, Vec<(String, String)>, usize) {
    // where each subgraph's name is, by byte range, past `name:` in its `@join__graph(...)`
    let mut spots: Vec<(usize, usize)> = vec![];
    let mut subgraphs = 0;
    for (at, _) in supergraph.match_indices("@join__graph(") {
        if supergraph[..at].trim_end().ends_with("directive") {
            continue;
        }
        subgraphs += 1;
        let arguments = &supergraph[at..];
        let arguments = &arguments[..arguments.find(')').unwrap_or(arguments.len())];
        let Some(name) = arguments.find("name:") else {
            continue;
        };
        let after = &arguments[name + "name:".len()..];
        let Some(open) = after.find('"') else {
            continue;
        };
        let start = at + name + "name:".len() + open + 1;
        let Some(len) = supergraph[start..].find('"') else {
            continue;
        };
        spots.push((start, start + len));
    }
    let mut names: Vec<String> = spots
        .iter()
        .map(|&(start, end)| supergraph[start..end].to_string())
        .collect();
    names.sort();
    names.dedup();
    let renamed: Vec<(String, String)> = names
        .iter()
        .enumerate()
        .map(|(i, name)| (format!("r{:03}_{name}", names.len() - i), name.clone()))
        .collect();
    let new_name = |old: &str| {
        renamed
            .iter()
            .find(|(_, name)| name == old)
            .map(|(new, _)| new.clone())
            .unwrap_or_else(|| old.to_string())
    };
    let mut out = String::with_capacity(supergraph.len() + 8 * spots.len());
    let mut last = 0;
    for &(start, end) in &spots {
        out.push_str(&supergraph[last..start]);
        out.push_str(&new_name(&supergraph[start..end]));
        last = end;
    }
    out.push_str(&supergraph[last..]);
    // `@override` names the subgraph it takes the field from
    for (new, old) in &renamed {
        out = out.replace(
            &format!("override: \"{old}\""),
            &format!("override: \"{new}\""),
        );
    }
    (out, renamed, subgraphs)
}

/// The names in `plan` back to what they were before `with_subgraphs_reversed`.
pub(super) fn names_back(plan: &str, renamed: &[(String, String)]) -> String {
    renamed.iter().fold(plan.to_string(), |plan, (new, old)| {
        plan.replace(
            &format!("service: \"{new}\""),
            &format!("service: \"{old}\""),
        )
    })
}
