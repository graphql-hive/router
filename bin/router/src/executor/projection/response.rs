//! The client response: `data` as the writer (`projection::writer`) writes it, and the errors
//! of the nulls it wrote. A null in a non-null place gets an error at the place it started,
//! unless an error already explains it. Also the pieces the writer and plugins share: entry
//! cells, object types, leaves and plugins' changes.

use crate::executor::execution::plan::{write_cell_raw, OperationRun};
use crate::executor::json_writer::json_string;
use crate::executor::operation_filter::PathSegment;
use crate::executor::program::{Part, NO_FIELD};
use crate::executor::projection::plan::layout::{EntryKind, FieldLayout, ObjectLayout};
use crate::executor::projection::writer::PartWriter;
use crate::executor::response::graphql_error::{
    GraphQLError, GraphQLErrorPath, GraphQLErrorPathSegment as Seg,
};
use crate::executor::response::storage::Cell;
use crate::pipeline::trie::{PathIndex, Trie};
use crate::query_planner::planner::schema::{TypeId, NONE};

/// The errors of the nulls the writer put where the type says non-null, and of the invalid
/// enum values it left out, that no other error explains
#[derive(Default)]
pub(crate) struct NullErrors {
    /// JSON objects, commas between them
    pub(crate) json: Vec<u8>,
    pub(crate) count: usize,
}

/// `{"data":…,"errors":[…]}`, the errors being the run's and then the null errors, which it
/// gives back. The fields `rejected` marks (what plugins took out of the operation) are
/// written as null, `patches` (what plugins changed in the data) as they say.
pub(crate) fn response(
    run: &OperationRun,
    extensions: &[u8],
    rejected: Option<&Trie>,
    patches: Option<&Patch>,
    out: &mut Vec<u8>,
) -> NullErrors {
    out.extend_from_slice(b"{\"data\":");
    let nulls = data(run, rejected, patches, out);
    let errors = &run.buffers.errors;
    if !errors.is_empty() || nulls.count > 0 {
        out.extend_from_slice(b",\"errors\":[");
        out.extend_from_slice(errors);
        if !errors.is_empty() && nulls.count > 0 {
            out.push(b',');
        }
        out.extend_from_slice(&nulls.json);
        out.push(b']');
    }
    if !extensions.is_empty() {
        out.extend_from_slice(b",\"extensions\":");
        out.extend_from_slice(extensions);
    }
    out.push(b'}');
    nulls
}

/// Only what goes under `data`. Gives back the errors of the nulls it wrote.
pub(crate) fn data(
    run: &OperationRun,
    rejected: Option<&Trie>,
    patches: Option<&Patch>,
    out: &mut Vec<u8>,
) -> NullErrors {
    let mut w = PartWriter::new(run, rejected, Part::Primary, None);
    w.root(patches, out);
    let nulls = w.nulls();
    if nulls.is_empty() {
        return NullErrors::default();
    }
    null_errors(run, &nulls)
}

/// `data` with each object's `__typename` first, asked for or not: what the response-shape
/// cost walk reads to tell which fragments apply. A null in a non-null place stays where it
/// is: what's around it was fetched, and costs.
pub(crate) fn typed_data(run: &OperationRun, rejected: Option<&Trie>, out: &mut Vec<u8>) {
    let mut w = PartWriter::new(run, rejected, Part::Primary, None);
    w.cost_shape = true;
    w.root(None, out);
}

/// A null the writer found, or an enum value the schema doesn't have
pub(crate) struct Found<'p> {
    pub(crate) path: Vec<Seg>,
    /// The field's type and name, `None` for an enum value
    pub(crate) field: Option<(TypeId, &'p str)>,
    /// The objects it's in (where their cells start)
    pub(crate) objects: Vec<u32>,
}

impl Found<'_> {
    pub(crate) fn error(&self, run: &OperationRun) -> GraphQLError {
        let mut error = match self.field {
            None => GraphQLError::from("Value is not a valid enum value"),
            Some((ty, name)) => {
                let mut error = GraphQLError::from(format!(
                    "Cannot return null for non-nullable field {}.{name}.",
                    run.schema.type_name(ty)
                ));
                error.extensions.code = Some("NON_NULL_VIOLATION".into());
                error
            }
        };
        error.path = Some(GraphQLErrorPath {
            segments: self.path.clone(),
        });
        error
    }
}

/// The errors for what the writer found: every enum value, and the nulls nothing explains
#[cold]
fn null_errors(run: &OperationRun, found: &[Found]) -> NullErrors {
    let errors = run_error_paths(run);
    let failed = failed_places(run);
    let mut out = Vec::new();
    let mut count = 0;
    for f in found {
        let objects = f.objects.iter().copied();
        if f.field.is_some() && explained(&f.path, objects, &errors, &failed) {
            continue;
        }
        if count > 0 {
            out.push(b',');
        }
        count += 1;
        // the same JSON `Found::error` makes, without building it first
        match f.field {
            Some((ty, name)) => {
                out.extend_from_slice(b"{\"message\":\"Cannot return null for non-nullable field ");
                out.extend_from_slice(run.schema.type_name(ty).as_bytes());
                out.push(b'.');
                out.extend_from_slice(name.as_bytes());
                out.extend_from_slice(b".\",\"path\":[");
            }
            None => out
                .extend_from_slice(b"{\"message\":\"Value is not a valid enum value\",\"path\":["),
        }
        for (n, s) in f.path.iter().enumerate() {
            if n > 0 {
                out.push(b',');
            }
            match s {
                Seg::String(k) => json_string(&mut out, k),
                Seg::Index(i) => out.extend_from_slice(itoa::Buffer::new().format(*i).as_bytes()),
            }
        }
        out.push(b']');
        if f.field.is_some() {
            out.extend_from_slice(b",\"extensions\":{\"code\":\"NON_NULL_VIOLATION\"}");
        }
        out.push(b'}');
    }
    NullErrors { json: out, count }
}

/// The paths of the errors the run has so far
fn run_error_paths(run: &OperationRun) -> Vec<Vec<Seg>> {
    if run.buffers.errors.is_empty() {
        return Vec::new();
    }
    read_run_errors(&run.buffers.errors)
        .into_iter()
        .filter_map(|e| e.path.map(|p| p.segments))
        .collect()
}

/// The run's errors, JSON objects with commas between them, read back as a list
pub(crate) fn read_run_errors(errors: &[u8]) -> Vec<GraphQLError> {
    let mut array = Vec::with_capacity(errors.len() + 2);
    array.push(b'[');
    array.extend_from_slice(errors);
    array.push(b']');
    let err = match sonic_rs::from_slice(&array) {
        Ok(list) => return list,
        Err(err) => err,
    };
    // The router wrote this text, but what's in it came from the subgraphs. If it doesn't
    // read back, that's a router bug: debug builds stop here. A release build logs it and
    // goes on without these errors, since a failed request must not cost the client its
    // response. The log leaves out the error's text, which quotes the errors: they can hold
    // subgraph data.
    debug_assert!(
        false,
        "the run's errors don't read back as JSON: {:?}",
        err.classify()
    );
    tracing::error!(
        target: crate::telemetry::logging::targets::GRAPHQL_EXECUTION,
        category = ?err.classify(),
        line = err.line(),
        column = err.column(),
        length = errors.len(),
        "the run's errors don't read back as JSON, they are left out"
    );
    Vec::new()
}

/// Where the failed requests would have put their data: the objects entity requests were
/// sent for, and paths of the others (a key, or `None` for any list item)
#[derive(Default)]
pub(crate) struct FailedPlaces {
    objects: Vec<u32>,
    regions: Vec<Vec<Option<String>>>,
}

pub(crate) fn failed_places(run: &OperationRun) -> FailedPlaces {
    let program = run.program;
    let mut objects = Vec::new();
    let mut regions = Vec::new();
    for &i in run.buffers.failed_requests.iter() {
        let r = &program.requests[i as usize];
        if matches!(r.kind, crate::executor::program::RequestKind::Entities(_)) {
            objects.extend(run.target_objects(i));
            continue;
        }
        match &r.affected_path {
            // `users.@|[User].reviews`: keys, `@` for any item, the type left out
            Some(path) => regions.push(
                path.split('.')
                    .map(|seg| seg.split('|').next().unwrap_or_default())
                    .map(|seg| (seg != "@").then(|| seg.to_string()))
                    .collect(),
            ),
            // a root request: the root fields it fetches
            None => regions.extend(
                program.layouts[program.root_layout as usize]
                    .entries
                    .iter()
                    .filter(|e| e.cell().is_some_and(|c| r.root_cells.contains(&c)))
                    .map(|e| vec![Some(e.response_key().to_string())]),
            ),
        }
    }
    objects.sort_unstable();
    FailedPlaces { objects, regions }
}

/// A null is explained by an error at its path, above it or below it, or by a failed request
/// that would have filled the place it's in
/// `objects`: the objects it's in (where their cells start)
pub(crate) fn explained<E: AsRef<[Seg]>>(
    path: &[Seg],
    mut objects: impl Iterator<Item = u32>,
    errors: &[E],
    failed: &FailedPlaces,
) -> bool {
    let overlaps = |e: &E| path.iter().zip(e.as_ref()).all(|(a, b)| a == b);
    let under = |r: &Vec<Option<String>>| {
        r.len() <= path.len()
            && r.iter().zip(path).all(|(want, s)| match (want, s) {
                (None, Seg::Index(_)) => true,
                (Some(k), Seg::String(s)) => k == s,
                _ => false,
            })
    };
    objects.any(|o| failed.objects.binary_search(&o).is_ok())
        || errors.iter().any(overlaps)
        || failed.regions.iter().any(under)
}

/// What plugins changed in the data, as a tree of response keys and list indexes. The writer
/// follows it next to the data and writes the changes in place.
#[derive(Default)]
pub(crate) struct Patch {
    pub(crate) change: Option<Change>,
    children: Vec<(PatchKey, Patch)>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum PatchKey {
    Key(Box<str>),
    Index(u32),
}

#[derive(Clone, Debug)]
pub(crate) enum Change {
    /// Null, bubbling up from a Non-Null place like a subgraph null does
    Null,
    /// A scalar or enum value, as JSON
    Json(Box<[u8]>),
}

impl Patch {
    /// A later change at the same path replaces the earlier one
    pub(crate) fn insert(&mut self, path: &[PatchKey], change: Change) {
        let mut node = self;
        for k in path {
            let i = match node.children.iter().position(|(c, _)| c == k) {
                Some(i) => i,
                None => {
                    node.children.push((k.clone(), Patch::default()));
                    node.children.len() - 1
                }
            };
            node = &mut node.children[i].1;
        }
        node.change = Some(change);
    }

    pub(crate) fn key(&self, key: &str) -> Option<&Patch> {
        self.children
            .iter()
            .find(|(k, _)| matches!(k, PatchKey::Key(k) if &**k == key))
            .map(|(_, p)| p)
    }

    pub(crate) fn index(&self, i: u32) -> Option<&Patch> {
        self.children
            .iter()
            .find(|(k, _)| *k == PatchKey::Index(i))
            .map(|(_, p)| p)
    }
}

/// The entries the writer writes for an object of type `ty` with `layout`, in order
pub(crate) fn visible_entries<'p>(
    run: &OperationRun<'p, '_>,
    layout: u32,
    ty: TypeId,
) -> Vec<&'p FieldLayout> {
    let program = run.program;
    let object_layout: &ObjectLayout = &program.layouts[layout as usize];
    let mut seen = vec![false; object_layout.duplicate_slot_count as usize];
    object_layout
        .entries
        .iter()
        .filter(|e| {
            if !e.holds(&run.buffers.cond_ok) || !e.applies_to(&program.guards, ty) {
                return false;
            }
            match e.duplicate_slot() {
                Some(slot) => !std::mem::replace(&mut seen[slot as usize], true),
                None => true,
            }
        })
        .collect()
}

/// The layout and concrete type of the object an `EntryKind::Object(children)` entry holds,
/// `None` when it's written as null
#[inline(always)]
pub(crate) fn object_type(
    run: &OperationRun,
    children: u32,
    class: u32,
    first: u32,
) -> Option<(u32, TypeId)> {
    let program = run.program;
    let children = &program.children[children as usize];
    if children.ty == NONE {
        return None;
    }
    let schema = run.schema;
    let types = schema.written_types(children.ty);
    let typename_cell = program.classes[class as usize].typename;
    let name = || {
        if typename_cell == NO_FIELD {
            return None;
        }
        run.arena
            .plain_str(run.arena.cells[(first + typename_cell as u32) as usize])
    };
    // one possible type: it's that one, unless it's @inaccessible or, on an abstract field, the
    // subgraph names another type, which makes the value null
    if types.len() == 1 {
        let t = types[0];
        let named_other = t != children.ty
            && name().is_some_and(|n| {
                schema.type_name(t).as_bytes() != n && schema.type_name(children.ty).as_bytes() != n
            });
        return (!named_other && !schema.types[t as usize].hidden).then_some((children.layout, t));
    }
    let name = name();
    // an interface object subgraph names the interface itself, and a subgraph that leaves
    // `__typename` out names nothing: write what doesn't hang on the object type. An interface
    // nothing implements never has a value, so it stays null
    let declared = (!types.is_empty()).then_some(children.ty);
    let found = match name {
        None => declared,
        Some(n) => types
            .iter()
            .copied()
            .find(|&t| schema.type_name(t).as_bytes() == n)
            .or_else(|| declared.filter(|&t| schema.type_name(t).as_bytes() == n)),
    };
    // an @inaccessible type is never shown to clients: null, like an unknown one
    match found {
        Some(t) if !schema.types[t as usize].hidden => Some((children.layout, t)),
        _ => None,
    }
}

/// Whether the enum value in `cell` is one of `ExecutionProgram::enums[values]` (an
/// `EntryKind::Enum(values)` entry); others are written as null
#[inline(always)]
pub(crate) fn valid_enum(run: &OperationRun, values: u32, cell: Cell) -> bool {
    let values = &run.program.enums[values as usize];
    run.arena
        .raw(cell)
        .is_some_and(|v| values.iter().any(|a| &**a == v))
}

/// The cell entry `e` reads in the object whose cells start at `first`, `Missing` when no
/// cell holds it
#[inline(always)]
pub(crate) fn entry_cell(run: &OperationRun, e: &FieldLayout, first: u32) -> Cell {
    match e.cell() {
        None => Cell::Missing,
        Some(cell) => run.arena.cells[(first + cell as u32) as usize],
    }
}

/// How writing a leaf went: a scalar or enum value, or anything at a leaf's place that
/// isn't null, a list level or an object
pub(crate) enum Leaf {
    Written,
    /// An enum value the schema doesn't have: null, with an error of its own
    BadEnum,
    /// Not a value of the field's type (an object or list for a leaf, a leaf for an object):
    /// null, a null that starts here
    Mismatch,
}

/// Writes a leaf value: the writers' shared last step, after nulls, lists and objects
#[inline(always)]
pub(crate) fn write_leaf(
    run: &OperationRun,
    e: &FieldLayout,
    cell: Cell,
    out: &mut Vec<u8>,
) -> Leaf {
    match (e.kind, cell) {
        (EntryKind::Enum(values), Cell::Raw(_)) if !valid_enum(run, values, cell) => {
            return Leaf::BadEnum
        }
        // a custom scalar that's an array
        (EntryKind::Scalar | EntryKind::CustomScalar, Cell::List { .. }) => {}
        (_, Cell::Object { .. } | Cell::List { .. }) | (EntryKind::Object(_), _) => {
            return Leaf::Mismatch
        }
        _ => {}
    }
    write_cell_raw(&run.arena, cell, out);
    Leaf::Written
}

/// Whether the root's fields `done` picks make `data` null. Only for mutations, between their
/// fields, so writing them out once more is fine.
pub(crate) fn root_is_null(
    run: &OperationRun,
    rejected: Option<&Trie>,
    done: impl Fn(u16) -> bool,
) -> bool {
    let mut w = PartWriter::new(run, rejected, Part::Primary, None);
    let object_layout = &run.program.layouts[run.program.root_layout as usize];
    let mut scratch = Vec::new();
    for e in object_layout.entries.iter() {
        let Some(cell_index) = e.cell() else {
            continue;
        };
        if e.kind == EntryKind::Typename || !done(cell_index) || !e.holds(&run.buffers.cond_ok) {
            continue;
        }
        // nothing merged yet: every field done so far came back null
        let cell = match run.root {
            Cell::Object { first, .. } => run.arena.cells[(first + cell_index as u32) as usize],
            _ => Cell::Missing,
        };
        // a root field authorization nulled, or one with nulled fields under it
        let found = rejected.and_then(|trie| {
            trie.find_segment_at_position(PathIndex::root(), PathSegment::Field(e.response_key()))
        });
        let at = match found {
            Some((_, true)) if e.non_null(0) => return true,
            Some((_, true)) => continue,
            Some((child, false)) => Some(child),
            None => None,
        };
        if w.root_field_nulls_data(e, cell, at, &mut scratch) {
            return true;
        }
    }
    false
}

/// How a value went
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Written {
    Clean,
    /// Written, but errors under it want the rest of their path
    Dirty,
    /// Null where the type says non-null: the parent has to be null. It may have errors
    /// under it too
    Null,
    /// Only in a deferred part: an earlier part's non-null field came back null, so that part
    /// wrote null above here. This part goes up to the nullable place that null stopped at,
    /// and writes nothing there.
    SentNull,
}

/// Appends a short slice without a memcpy call: two overlapping word copies. Most keys and
/// scalars are a few bytes, where the call costs more than the copy.
#[inline(always)]
pub(crate) fn put(out: &mut Vec<u8>, src: &[u8]) {
    let n = src.len();
    if n > 16 {
        out.extend_from_slice(src);
        return;
    }
    out.reserve(16);
    // SAFETY: 16 bytes are reserved past len, and every read stays inside `src`
    unsafe {
        let d = out.as_mut_ptr().add(out.len());
        let s = src.as_ptr();
        if n >= 8 {
            let a = s.cast::<u64>().read_unaligned();
            let b = s.add(n - 8).cast::<u64>().read_unaligned();
            d.cast::<u64>().write_unaligned(a);
            d.add(n - 8).cast::<u64>().write_unaligned(b);
        } else if n >= 4 {
            let a = s.cast::<u32>().read_unaligned();
            let b = s.add(n - 4).cast::<u32>().read_unaligned();
            d.cast::<u32>().write_unaligned(a);
            d.add(n - 4).cast::<u32>().write_unaligned(b);
        } else {
            for i in 0..n {
                *d.add(i) = *s.add(i);
            }
        }
        out.set_len(out.len() + n);
    }
}

/// Appends `"Type"`, a `__typename` value
#[inline(always)]
pub(crate) fn put_typename(run: &OperationRun, ty: TypeId, out: &mut Vec<u8>) {
    out.push(b'"');
    out.extend_from_slice(run.schema.type_name(ty).as_bytes());
    out.push(b'"');
}

#[cfg(test)]
mod tests {
    use super::read_run_errors;
    use crate::executor::execution::plan::OperationRun;
    use crate::query_planner::planner::doc::Parsed;
    use crate::query_planner::{PlannerSchemas, PlanningInput};

    #[test]
    fn run_errors_read_back() {
        let errors = read_run_errors(br#"{"message":"a"},{"message":"b","path":["x",0]}"#);
        assert_eq!(errors.len(), 2);
    }

    // debug builds stop at the bug, release builds go on without the errors
    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "don't read back as JSON"))]
    fn unreadable_run_errors_are_left_out() {
        assert!(read_run_errors(br#"{"message":"#).is_empty());
    }

    fn planned(
        planner: &PlannerSchemas,
        query: &str,
        defer: bool,
    ) -> std::sync::Arc<crate::executor::program::ExecutionProgram> {
        let input = PlanningInput {
            parsed: &Parsed::new(query.into()).unwrap(),
            name: None,
            labels: 0,
            rejected: &[],
            reuse: false,
            defer,
        };
        planner.program(&input, None, |_| usize::MAX, None).unwrap()
    }

    fn answer_all(run: &mut OperationRun, answer: &'static str) {
        let mut out = Vec::new();
        while !run.is_done() {
            out.clear();
            run.prepare_ready_requests(&mut out);
            for prepared in out.drain(..) {
                let body = bytes::Bytes::from_static(answer.as_bytes());
                run.complete(prepared.ticket, body);
            }
        }
    }

    /// The response for `query` when the subgraph answers `answer`
    fn respond(sdl: &str, query: &str, answer: &'static str) -> String {
        let planner = PlannerSchemas::new(sdl).unwrap();
        let program = planned(&planner, query, false);
        let mut run = OperationRun::new(&program, planner.schema(), b"{}");
        answer_all(&mut run, answer);
        String::from_utf8(run.finish().0).unwrap()
    }

    const GRID: &str = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") }
type Query @join__type(graph: A) { grid: [[Cell]] }
interface Node @join__type(graph: A) { box: Box }
type Cell implements Node @join__implements(graph: A, interface: "Node") @join__type(graph: A) { box: Box }
type Box @join__type(graph: A) { size: Int name: String! tags: [[String!]] }
"#;

    // The writer only makes a null's path once it finds the null: by then it's below two lists,
    // an alias, a fragment and a key two selections share. Every step has to be the one it took.
    #[test]
    fn a_nulls_path_is_made_below_lists_aliases_and_merged_keys() {
        let query = "{ rows: grid { b: box { size } ... on Node { b: box { title: name } } b: box { labels: tags } } }";
        let response = respond(
            GRID,
            query,
            r#"{"data":{"rows":[[],[null,{"__typename":"Cell","b":{"size":1,"title":"t","labels":[["x"],["y",null]]}},{"__typename":"Cell","b":{"size":2,"title":null,"labels":null}}]]}}"#,
        );
        insta::assert_snapshot!(response, @r#"{"data":{"rows":[[],[null,{"b":{"size":1,"title":"t","labels":[["x"],null]}},{"b":null}]]},"errors":[{"message":"Cannot return null for non-nullable field Box.tags.","path":["rows",1,1,"b","labels",1,1],"extensions":{"code":"NON_NULL_VIOLATION"}},{"message":"Cannot return null for non-nullable field Box.name.","path":["rows",1,2,"b","title"],"extensions":{"code":"NON_NULL_VIOLATION"}}]}"#);
    }

    // The null item stops at the inner list, so the walk goes on to the next items. Their objects
    // aren't its parents: it keeps its own field, not the first one that fails after it.
    #[test]
    fn a_null_item_isnt_blamed_on_a_later_items_field() {
        let sdl = GRID
            .replace("[[Cell]]", "[[Cell!]]")
            .replace("box: Box }", "box: Box! }");
        let response = respond(
            &sdl,
            "{ grid { box { name } } }",
            r#"{"data":{"grid":[[null],[{"box":null}]]}}"#,
        );
        insta::assert_snapshot!(response, @r#"{"data":{"grid":[null,null]},"errors":[{"message":"Cannot return null for non-nullable field Query.grid.","path":["grid",0,0],"extensions":{"code":"NON_NULL_VIOLATION"}},{"message":"Cannot return null for non-nullable field Cell.box.","path":["grid",1,0,"box"],"extensions":{"code":"NON_NULL_VIOLATION"}}]}"#);
    }

    /// The payloads for `query`, each subgraph request answered by `answer`, `None` when it fails
    fn payloads(
        sdl: &str,
        query: &str,
        answer: impl Fn(&[u8]) -> Option<&'static str>,
    ) -> Vec<String> {
        use crate::executor::projection::defer::{Incremental, IncrementalFormat};
        let planner = PlannerSchemas::new(sdl).unwrap();
        let program = planned(&planner, query, true);
        let mut run = OperationRun::new(&program, planner.schema(), b"{}");
        let mut parts = Incremental::new(IncrementalFormat::Spec, program.blocks.len(), vec![]);
        let mut out = Vec::new();
        while !run.is_done() {
            out.clear();
            run.prepare_ready_requests(&mut out);
            for prepared in out.drain(..) {
                let request = run.request_of(prepared.ticket);
                match answer(&prepared.body) {
                    Some(body) => {
                        run.complete(prepared.ticket, bytes::Bytes::from_static(body.as_bytes()));
                    }
                    None => run.fail_with(prepared.ticket, br#"{"message":"HTTP 500"}"#),
                }
                parts.take_errors(&mut run, Some(request));
            }
        }
        let mut payloads = Vec::new();
        while !parts.step(&mut run, None, &mut payloads) {}
        payloads
            .into_iter()
            .map(|p| String::from_utf8(p).unwrap())
            .collect()
    }

    // The null at `grid[0][0]` is the list's own: `@defer` in the operation doesn't make it the
    // `box` of the object in the next list
    #[test]
    fn with_defer_a_null_item_isnt_blamed_on_a_later_items_field() {
        let sdl = GRID
            .replace("[[Cell]]", "[[Cell!]]")
            .replace("box: Box }", "box: Box! }");
        let reply = r#"{"data":{"grid":[[null],[{"box":null}]]}}"#;
        let primary = payloads(
            &sdl,
            "{ grid { box { name } } ... @defer { __typename } }",
            |_| Some(reply),
        );
        insta::assert_snapshot!(primary[0], @r#"{"data":{"grid":[null,null]},"errors":[{"message":"Cannot return null for non-nullable field Query.grid.","path":["grid",0,0],"extensions":{"code":"NON_NULL_VIOLATION"}},{"message":"Cannot return null for non-nullable field Cell.box.","path":["grid",1,0,"box"],"extensions":{"code":"NON_NULL_VIOLATION"}}],"pending":[{"id":"0","path":[]}],"hasNext":true}"#);
        let deferred = payloads(
            &sdl,
            "{ __typename ... @defer { grid { box { name } } } }",
            |_| Some(reply),
        );
        insta::assert_snapshot!(deferred[1], @r#"{"incremental":[{"id":"0","data":{"grid":[null,null]},"errors":[{"message":"Cannot return null for non-nullable field Query.grid.","path":["grid",0,0],"extensions":{"code":"NON_NULL_VIOLATION"}},{"message":"Cannot return null for non-nullable field Cell.box.","path":["grid",1,0,"box"],"extensions":{"code":"NON_NULL_VIOLATION"}}]}],"completed":[{"id":"0"}],"hasNext":false}"#);
    }

    // B failed for the object in the second list, which explains that object's null, not the null
    // item in the first list: that one keeps its error
    #[test]
    fn with_defer_a_later_items_failed_request_doesnt_hide_a_null_items_error() {
        let sdl = r#"
schema { query: Query }
enum join__Graph { A @join__graph(name: "a", url: "") B @join__graph(name: "b", url: "") }
type Query @join__type(graph: A) @join__type(graph: B) { grid: [[Cell!]] @join__field(graph: A) }
type Cell @join__type(graph: A, key: "id") @join__type(graph: B, key: "id") {
  id: ID!
  size: Int! @join__field(graph: B)
}
"#;
        let primary = payloads(sdl, "{ grid { size } ... @defer { __typename } }", |body| {
            let entities = body.windows(9).any(|w| w == b"_entities");
            (!entities).then_some(r#"{"data":{"grid":[[null],[{"__typename":"Cell","id":"1"}]]}}"#)
        });
        insta::assert_snapshot!(primary[0], @r#"{"data":{"grid":[null,null]},"errors":[{"message":"HTTP 500"},{"message":"Cannot return null for non-nullable field Query.grid.","path":["grid",0,0],"extensions":{"code":"NON_NULL_VIOLATION"}}],"pending":[{"id":"0","path":[]}],"hasNext":true}"#);
    }

    // a deferred part's path starts at its object: the steps to it, then the ones below it
    #[test]
    fn a_deferred_parts_path_is_made_below_lists_and_aliases() {
        let query = r#"{ rows: grid { b: box { size ... @defer(label: "d") { labels: tags } } ... @defer(label: "e") { c: box { title: name } } } }"#;
        let payloads = payloads(GRID, query, |_| {
            Some(
                r#"{"data":{"rows":[[],[null,{"__typename":"Cell","b":{"size":1,"labels":[["x"],["y",null]]},"c":{"title":null}}]]}}"#,
            )
        });
        insta::assert_snapshot!(payloads.join("\n"), @r#"
        {"data":{"rows":[[],[null,{"b":{"size":1}}]]},"pending":[{"id":"0","path":["rows",1,1],"label":"e"},{"id":"1","path":["rows",1,1,"b"],"label":"d"}],"hasNext":true}
        {"incremental":[{"id":"0","data":{"c":null},"errors":[{"message":"Cannot return null for non-nullable field Box.name.","path":["rows",1,1,"c","title"],"extensions":{"code":"NON_NULL_VIOLATION"}}]},{"id":"1","data":{"labels":[["x"],null]},"errors":[{"message":"Cannot return null for non-nullable field Box.tags.","path":["rows",1,1,"b","labels",1,1],"extensions":{"code":"NON_NULL_VIOLATION"}}]}],"completed":[{"id":"0"},{"id":"1"}],"hasNext":false}
        "#);
    }
}
