//! Writes the client response by walking the client layouts from the root: per object, its
//! concrete type picks the layout, per entry a condition bit, the key, the cell. A non-null
//! field that ends up null cuts the output back to where its object started and nulls that
//! object instead, up to the nearest nullable place.
//!
//! Such a null gets an error at the place it started, unless an error already explains it.
//! The writer keeps no path on the way down: the error starts with an empty one, and each key
//! and list index it passes on the way back up is added to it. A response without such nulls
//! pays a length check per field.

use crate::executor::execution::plan::{write_cell_raw, OperationRun};
use crate::executor::operation_filter::PathSegment;
use crate::executor::projection::plan::layout::{Direct, EntryKind, FieldLayout, ObjectLayout};
use crate::executor::response::graphql_error::{
    GraphQLError, GraphQLErrorPath, GraphQLErrorPathSegment as Seg,
};
use crate::executor::response::storage::Cell;
use crate::fast_exec::program::{json_string, NO_FIELD};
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
    if patches.is_some_and(|p| matches!(p.change, Some(Change::Null))) {
        out.extend_from_slice(b"null");
        return NullErrors::default();
    }
    let mut w = Writer::new(run, rejected);
    w.root(patches, out);
    if w.open.is_empty() {
        return NullErrors::default();
    }
    null_errors(run, &w.open)
}

/// `data` with each object's `__typename` first, asked for or not: what the response-shape
/// cost walk reads to tell which fragments apply. A null in a non-null place stays where it
/// is: what's around it was fetched, and costs.
pub(crate) fn typed_data(run: &OperationRun, rejected: Option<&Trie>, out: &mut Vec<u8>) {
    let mut w = Writer::new(run, rejected);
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

/// A null the writer found, its path growing while the writer goes back up
struct Open<'p> {
    /// From the null up
    rev: Vec<Step<'p>>,
    /// The field the null is in, set on the way up. `None` for an invalid enum value.
    field: Option<(TypeId, &'p str)>,
    /// `field` won't change any more: it has been set, or the null is an invalid enum value,
    /// which has no field
    named: bool,
    /// The depth of the last place that added to the path
    at: u16,
}

#[derive(Clone, Copy)]
enum Step<'p> {
    /// The key, and the first cell of the object it's in
    Key(&'p str, u32),
    Index(u32),
}

/// The errors for what the writer found: every enum value, and the nulls nothing explains
#[cold]
fn null_errors(run: &OperationRun, open: &[Open]) -> NullErrors {
    let errors = run_error_paths(run);
    let failed = failed_places(run);
    let mut out = Vec::new();
    let mut count = 0;
    let mut path: Vec<Step> = Vec::new();
    for o in open {
        path.clear();
        path.extend(o.rev.iter().rev());
        let objects = path.iter().filter_map(|s| match *s {
            Step::Key(_, first) => Some(first),
            Step::Index(_) => None,
        });
        if o.field.is_some() && explained(&path, objects, &errors, &failed) {
            continue;
        }
        if count > 0 {
            out.push(b',');
        }
        count += 1;
        // the same JSON `Found::error` makes, without building it first
        match o.field {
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
        for (n, s) in path.iter().enumerate() {
            if n > 0 {
                out.push(b',');
            }
            match *s {
                Step::Key(k, _) => json_string(&mut out, k),
                Step::Index(i) => out.extend_from_slice(itoa::Buffer::new().format(i).as_bytes()),
            }
        }
        out.push(b']');
        if o.field.is_some() {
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
        if matches!(r.kind, crate::fast_exec::program::RequestKind::Entities(_)) {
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
pub(crate) fn explained<P: PathItem, E: AsRef<[Seg]>>(
    path: &[P],
    mut objects: impl Iterator<Item = u32>,
    errors: &[E],
    failed: &FailedPlaces,
) -> bool {
    let same = |a: &P, b: &Seg| match b {
        Seg::String(k) => a.key() == Some(k),
        Seg::Index(i) => a.index() == Some(*i),
    };
    let overlaps = |e: &E| path.iter().zip(e.as_ref()).all(|(a, b)| same(a, b));
    let under = |r: &Vec<Option<String>>| {
        r.len() <= path.len()
            && r.iter().zip(path).all(|(want, s)| match want {
                None => s.index().is_some(),
                Some(k) => s.key() == Some(k),
            })
    };
    objects.any(|o| failed.objects.binary_search(&o).is_ok())
        || errors.iter().any(overlaps)
        || failed.regions.iter().any(under)
}

/// A step of a path, owned or borrowed
pub(crate) trait PathItem {
    fn key(&self) -> Option<&str>;
    fn index(&self) -> Option<usize>;
}

impl PathItem for Seg {
    fn key(&self) -> Option<&str> {
        match self {
            Seg::String(k) => Some(k),
            Seg::Index(_) => None,
        }
    }
    fn index(&self) -> Option<usize> {
        match self {
            Seg::String(_) => None,
            Seg::Index(i) => Some(*i),
        }
    }
}

impl PathItem for Step<'_> {
    fn key(&self) -> Option<&str> {
        match self {
            Step::Key(k, _) => Some(k),
            Step::Index(_) => None,
        }
    }
    fn index(&self) -> Option<usize> {
        match self {
            Step::Key(..) => None,
            Step::Index(i) => Some(*i as usize),
        }
    }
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
    let mut w = Writer::new(run, rejected);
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
        scratch.clear();
        if w.value::<false>(e, cell, 0, at, None, 0, &mut scratch) == Written::Null {
            return true;
        }
    }
    false
}

/// A fixed selection needs no per-item type dispatch, guard evaluation or
/// duplicate tracking. Leave unusual values and error paths to the full writer.
fn fixed_object(run: &OperationRun, layout: u32, first: u32, out: &mut Vec<u8>) -> Option<()> {
    let mark = out.len();
    for e in &run.program.layouts[layout as usize].entries {
        e.write_key(out);
        // every entry of a fixed layout is `Direct`, so it has a cell
        let cell = run.arena.cells[(first + e.cell_index as u32) as usize];
        match (e.direct, cell) {
            (Direct::Scalar, Cell::Raw(span)) => put(out, run.arena.json(span)),
            (Direct::Scalar, Cell::True) => out.extend_from_slice(b"true"),
            (Direct::Scalar, Cell::False) => out.extend_from_slice(b"false"),
            (_, Cell::Missing | Cell::Null) if !e.non_null(0) => out.extend_from_slice(b"null"),
            (Direct::Object(child), Cell::Object { first, .. }) => {
                fixed_object(run, child, first, out)?
            }
            (Direct::ObjectList(child), Cell::List { start, len }) => {
                out.push(b'[');
                for (i, &item) in run.arena.list(start, len).iter().enumerate() {
                    if i != 0 {
                        out.push(b',');
                    }
                    match item {
                        Cell::Object { first, .. } => fixed_object(run, child, first, out)?,
                        Cell::Null if !e.non_null(1) => out.extend_from_slice(b"null"),
                        _ => return None,
                    }
                }
                out.push(b']');
            }
            _ => return None,
        }
    }
    if mark == out.len() {
        out.push(b'{');
    } else {
        out[mark] = b'{';
    }
    out.push(b'}');
    Some(())
}

struct Writer<'r, 'p, 's> {
    run: &'r OperationRun<'p, 's>,
    rejected: Option<&'r Trie<'r>>,
    /// The nulls in non-null places and invalid enum values so far, see the module docs
    open: Vec<Open<'p>>,
    /// every object gets its `__typename` and nulls don't bubble up, see `typed_data`
    cost_shape: bool,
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
    /// Only from the part writer: an earlier part's non-null field came back null, so that
    /// part wrote null above here. This part goes up to the nullable place that null stopped
    /// at, and writes nothing there.
    SentNull,
}

impl<'r, 'p, 's> Writer<'r, 'p, 's> {
    fn new(run: &'r OperationRun<'p, 's>, rejected: Option<&'r Trie<'r>>) -> Self {
        Writer {
            run,
            rejected,
            open: Vec::new(),
            cost_shape: false,
        }
    }

    fn root(&mut self, patches: Option<&Patch>, out: &mut Vec<u8>) {
        let run = self.run;
        let Cell::Object { first, .. } = run.root else {
            out.extend_from_slice(b"null");
            return;
        };
        let (layout, ty) = (run.program.root_layout, run.program.root_ty);
        if patches.is_none()
            && self.rejected.is_none()
            && !self.cost_shape
            && run.program.layouts[layout as usize].fixed
        {
            let mark = out.len();
            if fixed_object(run, layout, first, out).is_some() {
                return;
            }
            out.truncate(mark);
        }
        let at = self.rejected.map(|_| PathIndex::root());
        // without patches the writer is built without their checks
        let written = match patches {
            Some(_) => self.object::<true>(layout, ty, first, at, patches, 0, out),
            None => self.object::<false>(layout, ty, first, at, None, 0, out),
        };
        if written == Written::Null {
            out.extend_from_slice(b"null");
        }
    }

    /// A null starts here, `bad_enum` when it's an enum value the schema doesn't have
    #[cold]
    fn origin(&mut self, bad_enum: bool) {
        self.open.push(Open {
            rev: Vec::new(),
            field: None,
            named: bad_enum,
            at: u16::MAX,
        });
    }

    /// The errors deeper than `depth` (the last ones, the writer goes depth first) are under
    /// this place: they get `step` added, and the field's name when it's the first key
    fn up(&mut self, depth: u16, step: Step<'p>, field: Option<(TypeId, &'p str)>) {
        for o in self.open.iter_mut().rev() {
            if o.at <= depth {
                break;
            }
            o.at = depth;
            if !o.named && field.is_some() {
                o.named = true;
                o.field = field;
            }
            o.rev.push(step);
        }
    }

    /// The errors under entry `entry_index` of an object of type `ty`
    #[cold]
    #[inline(never)]
    fn up_key(
        &mut self,
        depth: u16,
        object_layout: &'p ObjectLayout,
        entry_index: usize,
        ty: TypeId,
        first: u32,
    ) {
        let e = &object_layout.entries[entry_index];
        let field = Some((ty, object_layout.field_name(entry_index, e)));
        self.up(depth, Step::Key(e.response_key(), first), field);
    }

    /// The errors under list item `i`
    #[cold]
    #[inline(never)]
    fn up_index(&mut self, depth: u16, i: u32) {
        self.up(depth, Step::Index(i), None);
    }

    // the writer's state as arguments: one call per value, a struct would cost more
    #[allow(clippy::too_many_arguments)]
    fn object<const PATCHED: bool>(
        &mut self,
        layout: u32,
        ty: TypeId,
        first: u32,
        // where this object is in `rejected`, `None` when nothing under it is
        at: Option<PathIndex>,
        // what plugins changed under this object
        patch: Option<&Patch>,
        // how deep it is, see `Open::at`
        depth: u16,
        out: &mut Vec<u8>,
    ) -> Written {
        let program: &'p crate::fast_exec::program::ExecutionProgram = self.run.program;
        // a fragment segment names the object's own type
        let typed = match (self.rejected, at) {
            (Some(trie), Some(at)) => trie
                .find_segment_at_position(at, PathSegment::Fragment(self.run.schema.type_name(ty)))
                .map(|(i, _)| i),
            _ => None,
        };
        let object_layout: &ObjectLayout = &program.layouts[layout as usize];
        let mark = out.len();
        if self.cost_shape {
            out.extend_from_slice(b",\"__typename\":\"");
            out.extend_from_slice(self.run.schema.type_name(ty).as_bytes());
            out.push(b'"');
        }
        let mut dirty = false;
        let mut dups = 0u64;
        // more than 64 repeated keys: a bit per key in a vector (rare, so it allocates)
        let mut wide = if object_layout.duplicate_slot_count > 64 {
            vec![0u64; (object_layout.duplicate_slot_count as usize).div_ceil(64)]
        } else {
            Vec::new()
        };
        for (entry_index, e) in object_layout.entries.iter().enumerate() {
            // The plan has already checked the guards and duplicate rules.
            // Preserve the full path for masks, patches and null propagation.
            if !PATCHED && self.rejected.is_none() && e.direct == Direct::Scalar {
                // a `Direct` entry always has a cell
                let cell = &self.run.arena.cells[(first + e.cell_index as u32) as usize];
                if let Cell::Raw(span) = cell {
                    e.write_key(out);
                    put(out, self.run.arena.json(*span));
                    continue;
                }
            }
            if !e.holds(&self.run.buffers.cond_ok) || !e.applies_to(&program.guards, ty) {
                continue;
            }
            if let Some(slot) = e.duplicate_slot() {
                let bit = 1u64 << (slot & 63);
                let word = if wide.is_empty() {
                    &mut dups
                } else {
                    &mut wide[slot as usize / 64]
                };
                if *word & bit != 0 {
                    continue;
                }
                *word |= bit;
            }
            e.write_key(out);
            if e.kind == EntryKind::Typename {
                put_typename(self.run, ty, out);
                continue;
            }
            let cell = entry_cell(self.run, e, first);
            let mut below = None;
            // authorization or a plugin nulled it: it has an error, or needs none
            let mut forced = false;
            if let (Some(trie), Some(at)) = (self.rejected, at) {
                let key = e.response_key();
                for pos in [Some(at), typed].into_iter().flatten() {
                    match trie.find_segment_at_position(pos, PathSegment::Field(key)) {
                        Some((_, true)) => forced = true,
                        Some((child, false)) => below = Some(child),
                        None => {}
                    }
                }
            }
            let mut changed = None;
            if let Some(p) = patch
                .filter(|_| PATCHED)
                .and_then(|p| p.key(e.response_key()))
            {
                match &p.change {
                    Some(Change::Null) => forced = true,
                    Some(Change::Json(json)) => {
                        out.extend_from_slice(json);
                        continue;
                    }
                    None => changed = Some(p),
                }
            }
            if forced {
                out.extend_from_slice(b"null");
                // the cost shape keeps the object around it, like any null there
                if e.non_null(0) && !self.cost_shape {
                    out.truncate(mark);
                    return Written::Null;
                }
                continue;
            }
            // most entries: a scalar the subgraph sent, copied as it is
            if let Cell::Raw(span) = cell {
                if e.kind.is_scalar() && e.list_depth == 0 {
                    put(out, self.run.arena.json(span));
                    continue;
                }
            }
            let written = self.value::<PATCHED>(e, cell, 0, below, changed, depth + 1, out);
            if written != Written::Clean {
                self.up_key(depth, object_layout, entry_index, ty, first);
                if written == Written::Null {
                    out.truncate(mark);
                    return Written::Null;
                }
                dirty = true;
            }
        }
        // the first key's comma is the object's `{`
        if out.len() == mark {
            out.push(b'{');
        } else {
            out[mark] = b'{';
        }
        out.push(b'}');
        if dirty {
            Written::Dirty
        } else {
            Written::Clean
        }
    }

    /// Writes `cell` at list level `level` of entry `e`.
    // the writer's state as arguments: one call per value, a struct would cost more
    #[allow(clippy::too_many_arguments)]
    fn value<const PATCHED: bool>(
        &mut self,
        e: &FieldLayout,
        cell: Cell,
        level: u8,
        at: Option<PathIndex>,
        patch: Option<&Patch>,
        depth: u16,
        out: &mut Vec<u8>,
    ) -> Written {
        let non_null = e.non_null(level) && !self.cost_shape;
        // a null from below stopped here when this is nullable: errors under it may want their
        // path, so it's dirty
        let null = |out: &mut Vec<u8>| {
            out.extend_from_slice(b"null");
            if non_null {
                Written::Null
            } else {
                Written::Dirty
            }
        };
        // a null that starts here, not one coming up from below
        let start = |w: &mut Self, out: &mut Vec<u8>| {
            out.extend_from_slice(b"null");
            if non_null {
                w.origin(false);
                Written::Null
            } else {
                Written::Clean
            }
        };
        match (cell, e.kind) {
            (Cell::Missing | Cell::Null, _) => start(self, out),
            (Cell::List { start: first, len }, _) if level < e.list_depth => {
                let mark = out.len();
                let mut dirty = false;
                out.push(b'[');
                for i in 0..len {
                    if i > 0 {
                        out.push(b',');
                    }
                    let item = self.run.arena.items[(first + i) as usize];
                    let mut changed = None;
                    if let Some(p) = patch.filter(|_| PATCHED).and_then(|p| p.index(i)) {
                        match &p.change {
                            // a plugin nulled it: no error of ours
                            Some(Change::Null) if e.non_null(level + 1) => {
                                out.truncate(mark);
                                return null(out);
                            }
                            Some(Change::Null) => {
                                out.extend_from_slice(b"null");
                                continue;
                            }
                            Some(Change::Json(json)) => {
                                out.extend_from_slice(json);
                                continue;
                            }
                            None => changed = Some(p),
                        }
                    }
                    let written =
                        self.value::<PATCHED>(e, item, level + 1, at, changed, depth + 1, out);
                    if written != Written::Clean {
                        self.up_index(depth, i);
                        if written == Written::Null {
                            out.truncate(mark);
                            return null(out);
                        }
                        dirty = true;
                    }
                }
                out.push(b']');
                if dirty {
                    Written::Dirty
                } else {
                    Written::Clean
                }
            }
            _ if level < e.list_depth => start(self, out),
            (Cell::Object { class, first }, EntryKind::Object(children)) => {
                let Some((layout, ty)) = object_type(self.run, children, class, first) else {
                    return start(self, out);
                };
                let mark = out.len();
                match self.object::<PATCHED>(layout, ty, first, at, patch, depth + 1, out) {
                    Written::Null => {
                        out.truncate(mark);
                        null(out)
                    }
                    w => w,
                }
            }
            _ => match write_leaf(self.run, e, cell, out) {
                Leaf::Written => Written::Clean,
                Leaf::BadEnum => {
                    self.origin(true);
                    null(out)
                }
                Leaf::Mismatch => start(self, out),
            },
        }
    }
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
}
