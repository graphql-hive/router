//! Writes the client response by walking the client layouts from the root: per object, its
//! concrete type picks the layout, per entry a condition bit, the key, the cell. A non-null
//! field that ends up null cuts the output back to where its object started and nulls that
//! object instead, up to the nearest nullable place.
//!
//! Such a null gets an error at the place it started, unless an error already explains it.
//! The writer only sets a flag when it happens; then a second pass writes it all once more,
//! this time keeping the path, to find where. A response without nulls pays nothing.

use crate::executor::execution::plan::{write_cell_raw, Run};
use crate::executor::operation_filter::PathSegment;
use crate::executor::projection::plan::layout::{Entry, EntryKind, Layout, KEY_WINDOW, NO_DUP};
use crate::executor::response::graphql_error::{
    GraphQLError, GraphQLErrorPath, GraphQLErrorPathSegment as Seg,
};
use crate::executor::response::storage::Cell;
use crate::fast_exec::program::NO_FIELD;
use crate::pipeline::trie::{PathIndex, Trie};
use crate::query_planner::planner::schema::{TypeId, NONE};

/// `{"data":…,"errors":[…]}`; returns how many errors it wrote. The fields `rejected` marks
/// (what plugins took out of the operation) are written as null, `patches` (what plugins
/// changed in the data) as they say.
pub(crate) fn response(
    run: &Run,
    extensions: &[u8],
    rejected: Option<&Trie>,
    patches: Option<&Patch>,
    out: &mut Vec<u8>,
) -> usize {
    out.extend_from_slice(b"{\"data\":");
    let (nulls, null_count) = data(run, rejected, patches, out);
    let errors = &run.s.errors;
    if !errors.is_empty() || null_count > 0 {
        out.extend_from_slice(b",\"errors\":[");
        out.extend_from_slice(errors);
        if !errors.is_empty() && null_count > 0 {
            out.push(b',');
        }
        out.extend_from_slice(&nulls);
        out.push(b']');
    }
    if !extensions.is_empty() {
        out.extend_from_slice(b",\"extensions\":");
        out.extend_from_slice(extensions);
    }
    out.push(b'}');
    run.s.error_count + null_count
}

/// Only what goes under `data`. Gives back the errors of the nulls it wrote (JSON objects,
/// commas between them) and how many.
pub(crate) fn data(
    run: &Run,
    rejected: Option<&Trie>,
    patches: Option<&Patch>,
    out: &mut Vec<u8>,
) -> (Vec<u8>, usize) {
    if patches.is_some_and(|p| matches!(p.change, Some(Change::Null))) {
        out.extend_from_slice(b"null");
        return (Vec::new(), 0);
    }
    let mut w = Writer::new(run, rejected);
    w.root::<false>(patches, out);
    if !w.nulled {
        return (Vec::new(), 0);
    }
    // once more, keeping the path, for where the nulls started
    let mut w = Writer::new(run, rejected);
    w.root::<true>(patches, &mut Vec::new());
    null_errors(run, &w.found)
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
    pub(crate) fn error(&self, run: &Run) -> GraphQLError {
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

#[derive(Clone, Copy)]
enum Step<'p> {
    /// Key, object type, field name, the object's first cell
    Key(&'p str, TypeId, &'p str, u32),
    Index(u32),
}

/// The errors for what the writer found: every enum value, and the nulls nothing explains
#[cold]
fn null_errors(run: &Run, found: &[Found]) -> (Vec<u8>, usize) {
    let errors = run_error_paths(run);
    let failed = failed_places(run);
    let mut out = Vec::new();
    let mut count = 0;
    for f in found {
        if f.field.is_some() && explained(f, &errors, &failed) {
            continue;
        }
        if count > 0 {
            out.push(b',');
        }
        count += 1;
        let _ = sonic_rs::to_writer(&mut out, &f.error(run));
    }
    (out, count)
}

/// The paths of the errors the run has so far
fn run_error_paths(run: &Run) -> Vec<Vec<Seg>> {
    if run.s.errors.is_empty() {
        return Vec::new();
    }
    let mut array = Vec::with_capacity(run.s.errors.len() + 2);
    array.push(b'[');
    array.extend_from_slice(&run.s.errors);
    array.push(b']');
    let errors: Vec<GraphQLError> = sonic_rs::from_slice(&array).unwrap_or_default();
    errors
        .into_iter()
        .filter_map(|e| e.path.map(|p| p.segments))
        .collect()
}

/// Where the failed requests would have put their data: the objects entity requests were
/// sent for, and paths of the others (a key, or `None` for any list item)
#[derive(Default)]
pub(crate) struct FailedPlaces {
    objects: Vec<u32>,
    regions: Vec<Vec<Option<String>>>,
}

pub(crate) fn failed_places(run: &Run) -> FailedPlaces {
    let program = run.program;
    let mut objects = Vec::new();
    let mut regions = Vec::new();
    for &i in run.s.failed_requests.iter() {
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
                    .filter(|e| r.root_cells.contains(&e.field))
                    .map(|e| vec![Some(e.response_key().to_string())]),
            ),
        }
    }
    objects.sort_unstable();
    FailedPlaces { objects, regions }
}

/// A null is explained by an error at its path, above it or below it, or by a failed request
/// that would have filled the place it's in
pub(crate) fn explained<E: AsRef<[Seg]>>(f: &Found, errors: &[E], failed: &FailedPlaces) -> bool {
    let path = &f.path[..];
    let in_failed = f
        .objects
        .iter()
        .any(|o| failed.objects.binary_search(o).is_ok());
    let overlaps = |e: &E| path.iter().zip(e.as_ref()).all(|(a, b)| a == b);
    let under = |r: &Vec<Option<String>>| {
        r.len() <= path.len()
            && r.iter().zip(path).all(|(want, s)| match (want, s) {
                (None, Seg::Index(_)) => true,
                (Some(k), Seg::String(key)) => k == key,
                _ => false,
            })
    };
    in_failed || errors.iter().any(overlaps) || failed.regions.iter().any(under)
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
pub(crate) fn visible_entries<'p>(run: &Run<'p, '_>, layout: u32, ty: TypeId) -> Vec<&'p Entry> {
    let program = run.program;
    let l: &Layout = &program.layouts[layout as usize];
    let mut seen = vec![false; l.dups as usize];
    l.entries
        .iter()
        .filter(|e| {
            if e.cond != 0 && !run.s.cond_ok[e.cond as usize] {
                return false;
            }
            if e.types != 0 && program.guards[e.types as usize].binary_search(&ty).is_err() {
                return false;
            }
            if e.dup != NO_DUP {
                return !std::mem::replace(&mut seen[e.dup as usize], true);
            }
            true
        })
        .collect()
}

/// The layout and concrete type of the object `e` holds, `None` when it's written as null
#[inline(always)]
pub(crate) fn object_type(run: &Run, e: &Entry, class: u32, first: u32) -> Option<(u32, TypeId)> {
    let program = run.program;
    let children = &program.children[e.child as usize];
    if children.ty == NONE {
        return None;
    }
    let schema = run.schema;
    let types = schema.possible_all(children.ty);
    if types.len() == 1 {
        return Some((children.layout, types[0]));
    }
    let tn = program.classes[class as usize].typename;
    let name = if tn == NO_FIELD {
        None
    } else {
        run.arena
            .plain_str(run.arena.cells[(first + tn as u32) as usize])
    };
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

/// Whether the enum value in `cell` is one `e`'s enum has; others are written as null
#[inline(always)]
pub(crate) fn valid_enum(run: &Run, e: &Entry, cell: Cell) -> bool {
    let values = &run.program.enums[e.child as usize];
    run.arena
        .raw(cell)
        .is_some_and(|v| values.iter().any(|a| &**a == v))
}

/// Whether the root's fields `done` picks make `data` null. Only for mutations, between their
/// fields, so writing them out once more is fine.
pub fn root_is_null(run: &Run, done: impl Fn(u16) -> bool) -> bool {
    let mut w = Writer::new(run, None);
    let l = &run.program.layouts[run.program.root_layout as usize];
    let mut scratch = Vec::new();
    for e in l.entries.iter() {
        if e.kind == EntryKind::Typename || e.field == NO_FIELD || !done(e.field) {
            continue;
        }
        if e.cond != 0 && !run.s.cond_ok[e.cond as usize] {
            continue;
        }
        // nothing merged yet: every field done so far came back null
        let cell = match run.root {
            Cell::Object { first, .. } => run.arena.cells[(first + e.field as u32) as usize],
            _ => Cell::Missing,
        };
        scratch.clear();
        if w.value::<false, false>(e, cell, 0, None, None, &mut scratch)
            .is_err()
        {
            return true;
        }
    }
    false
}

struct Writer<'r, 'p, 's> {
    run: &'r Run<'p, 's>,
    rejected: Option<&'r Trie<'r>>,
    /// A non-null place came out null, or an enum value was bad: the second pass has work
    nulled: bool,
    /// Second pass only: where the writer is, what it found, and whether the next null is one
    /// a plugin or authorization put there (that one has its own error, or needs none)
    path: Vec<Step<'p>>,
    found: Vec<Found<'p>>,
    forced: bool,
}

/// The value is null where the type says non-null: the parent has to be null
struct Null;

impl<'r, 'p, 's> Writer<'r, 'p, 's> {
    fn new(run: &'r Run<'p, 's>, rejected: Option<&'r Trie<'r>>) -> Self {
        Writer {
            run,
            rejected,
            nulled: false,
            path: Vec::new(),
            found: Vec::new(),
            forced: false,
        }
    }

    /// `TRACK`: the second pass, see the module docs
    fn root<const TRACK: bool>(&mut self, patches: Option<&Patch>, out: &mut Vec<u8>) {
        let run = self.run;
        let Cell::Object { first, .. } = run.root else {
            out.extend_from_slice(b"null");
            return;
        };
        let (layout, ty) = (run.program.root_layout, run.program.root_ty);
        let at = self.rejected.map(|_| PathIndex::root());
        // without patches the writer is built without their checks
        let written = match patches {
            Some(_) => self.object::<true, TRACK>(layout, ty, first, at, patches, out),
            None => self.object::<false, TRACK>(layout, ty, first, at, None, out),
        };
        if written.is_err() {
            out.extend_from_slice(b"null");
        }
    }

    /// A null starts here, `bad_enum` when it's an enum value the schema doesn't have
    #[inline(always)]
    fn origin<const TRACK: bool>(&mut self, non_null: bool, bad_enum: bool) {
        let forced = TRACK && std::mem::take(&mut self.forced);
        if !non_null && !bad_enum {
            return;
        }
        self.nulled = true;
        if TRACK && !(forced && !bad_enum) {
            self.record(bad_enum);
        }
    }

    #[cold]
    fn record(&mut self, bad_enum: bool) {
        let field = self.path.iter().rev().find_map(|s| match *s {
            Step::Key(_, ty, name, _) => Some((ty, name)),
            Step::Index(_) => None,
        });
        let objects = self
            .path
            .iter()
            .filter_map(|s| match *s {
                Step::Key(.., first) => Some(first),
                Step::Index(_) => None,
            })
            .collect();
        let path = self
            .path
            .iter()
            .map(|s| match *s {
                Step::Key(k, ..) => Seg::String(k.to_string()),
                Step::Index(i) => Seg::Index(i as usize),
            })
            .collect();
        self.found.push(Found {
            path,
            field: field.filter(|_| !bad_enum),
            objects,
        });
    }

    fn object<const PATCHED: bool, const TRACK: bool>(
        &mut self,
        layout: u32,
        ty: TypeId,
        first: u32,
        // where this object is in `rejected`, `None` when nothing under it is
        at: Option<PathIndex>,
        // what plugins changed under this object
        patch: Option<&Patch>,
        out: &mut Vec<u8>,
    ) -> Result<(), Null> {
        let program: &'p crate::fast_exec::program::Program = self.run.program;
        // a fragment segment names the object's own type
        let typed = match (self.rejected, at) {
            (Some(trie), Some(at)) => trie
                .find_segment_at_position(at, PathSegment::Fragment(self.run.schema.type_name(ty)))
                .map(|(i, _)| i),
            _ => None,
        };
        let l: &Layout = &program.layouts[layout as usize];
        let mark = out.len();
        let mut dups = 0u64;
        // more than 64 repeated keys: a bit per key in a vector (rare, so it allocates)
        let mut wide = if l.dups > 64 {
            vec![0u64; (l.dups as usize).div_ceil(64)]
        } else {
            Vec::new()
        };
        for (n, e) in l.entries.iter().enumerate() {
            if e.cond != 0 && !self.run.s.cond_ok[e.cond as usize] {
                continue;
            }
            if e.types != 0 && program.guards[e.types as usize].binary_search(&ty).is_err() {
                continue;
            }
            if e.dup != NO_DUP {
                let bit = 1u64 << (e.dup & 63);
                let word = if wide.is_empty() {
                    &mut dups
                } else {
                    &mut wide[e.dup as usize / 64]
                };
                if *word & bit != 0 {
                    continue;
                }
                *word |= bit;
            }
            match &e.long_key {
                Some(k) => out.extend_from_slice(k),
                None => put_window(out, &e.key, e.key_len),
            }
            if e.kind == EntryKind::Typename {
                out.push(b'"');
                out.extend_from_slice(self.run.schema.type_name(ty).as_bytes());
                out.push(b'"');
                continue;
            }
            let mut cell = if e.field == NO_FIELD {
                Cell::Missing
            } else {
                self.run.arena.cells[(first + e.field as u32) as usize]
            };
            let mut below = None;
            let mut forced = false;
            if let (Some(trie), Some(at)) = (self.rejected, at) {
                let key = entry_key(e);
                for pos in [Some(at), typed].into_iter().flatten() {
                    match trie.find_segment_at_position(pos, PathSegment::Field(key)) {
                        Some((_, true)) => {
                            cell = Cell::Missing;
                            forced = true;
                        }
                        Some((child, false)) => below = Some(child),
                        None => {}
                    }
                }
            }
            let mut changed = None;
            if let Some(p) = patch.filter(|_| PATCHED).and_then(|p| p.key(entry_key(e))) {
                match &p.change {
                    Some(Change::Null) => {
                        cell = Cell::Missing;
                        forced = true;
                    }
                    Some(Change::Json(json)) => {
                        out.extend_from_slice(json);
                        continue;
                    }
                    None => changed = Some(p),
                }
            }
            // most entries: a scalar the subgraph sent, copied as it is
            if let (EntryKind::Scalar, 0, Cell::Raw(span)) = (e.kind, e.depth, cell) {
                put(out, self.run.arena.json(span));
                continue;
            }
            if TRACK {
                self.forced = forced;
                self.path
                    .push(Step::Key(e.response_key(), ty, l.field_name(n, e), first));
            }
            let written = self.value::<PATCHED, TRACK>(e, cell, 0, below, changed, out);
            if TRACK {
                self.path.pop();
            }
            if written.is_err() {
                out.truncate(mark);
                return Err(Null);
            }
        }
        // the first key's comma is the object's `{`
        if out.len() == mark {
            out.push(b'{');
        } else {
            out[mark] = b'{';
        }
        out.push(b'}');
        Ok(())
    }

    /// Writes `cell` at list level `level` of entry `e`.
    fn value<const PATCHED: bool, const TRACK: bool>(
        &mut self,
        e: &Entry,
        cell: Cell,
        level: u8,
        at: Option<PathIndex>,
        patch: Option<&Patch>,
        out: &mut Vec<u8>,
    ) -> Result<(), Null> {
        let non_null = e.non_null & (1 << level) != 0;
        let null = |out: &mut Vec<u8>| {
            out.extend_from_slice(b"null");
            if non_null {
                Err(Null)
            } else {
                Ok(())
            }
        };
        // a null that starts here, not one coming up from below
        let start = |w: &mut Self, out: &mut Vec<u8>| {
            w.origin::<TRACK>(non_null, false);
            null(out)
        };
        match cell {
            Cell::Missing | Cell::Null => start(self, out),
            Cell::List { start: first, len } if level < e.depth => {
                let mark = out.len();
                out.push(b'[');
                for i in 0..len {
                    if i > 0 {
                        out.push(b',');
                    }
                    let mut item = self.run.arena.items[(first + i) as usize];
                    let mut changed = None;
                    let mut forced = false;
                    if let Some(p) = patch.filter(|_| PATCHED).and_then(|p| p.index(i)) {
                        match &p.change {
                            Some(Change::Null) => {
                                item = Cell::Missing;
                                forced = true;
                            }
                            Some(Change::Json(json)) => {
                                out.extend_from_slice(json);
                                continue;
                            }
                            None => changed = Some(p),
                        }
                    }
                    if TRACK {
                        self.forced = forced;
                        self.path.push(Step::Index(i));
                    }
                    let written =
                        self.value::<PATCHED, TRACK>(e, item, level + 1, at, changed, out);
                    if TRACK {
                        self.path.pop();
                    }
                    if written.is_err() {
                        out.truncate(mark);
                        return null(out);
                    }
                }
                out.push(b']');
                Ok(())
            }
            _ if level < e.depth => start(self, out),
            Cell::Object { class, first } if e.kind == EntryKind::Object => {
                let Some((layout, ty)) = object_type(self.run, e, class, first) else {
                    return start(self, out);
                };
                let mark = out.len();
                match self.object::<PATCHED, TRACK>(layout, ty, first, at, patch, out) {
                    Ok(()) => Ok(()),
                    Err(Null) => {
                        out.truncate(mark);
                        null(out)
                    }
                }
            }
            Cell::Raw(_) if e.kind == EntryKind::Enum => {
                if valid_enum(self.run, e, cell) {
                    write_cell_raw(&self.run.arena, cell, out);
                    Ok(())
                } else {
                    self.origin::<TRACK>(non_null, true);
                    null(out)
                }
            }
            // a custom scalar that's an array
            Cell::List { .. } if e.kind == EntryKind::Scalar => {
                write_cell_raw(&self.run.arena, cell, out);
                Ok(())
            }
            Cell::Object { .. } | Cell::List { .. } => start(self, out),
            _ if e.kind == EntryKind::Object => start(self, out),
            _ => {
                write_cell_raw(&self.run.arena, cell, out);
                Ok(())
            }
        }
    }
}

/// An entry's response key, read back from its `,"key":`
pub(crate) fn entry_key(e: &Entry) -> &str {
    e.response_key()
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

/// Appends the first `len` bytes of a key window: copies the whole window, keeps `len`.
#[inline(always)]
fn put_window(out: &mut Vec<u8>, window: &[u8; KEY_WINDOW], len: u8) {
    out.reserve(KEY_WINDOW);
    // SAFETY: KEY_WINDOW bytes are reserved past len, and len <= KEY_WINDOW
    unsafe {
        let d = out.as_mut_ptr().add(out.len());
        std::ptr::copy_nonoverlapping(window.as_ptr(), d, KEY_WINDOW);
        out.set_len(out.len() + len as usize);
    }
}
