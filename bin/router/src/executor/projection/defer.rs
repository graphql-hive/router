//! `@defer` parts. A deferred fragment's fields are layout entries under its block's condition
//! atom (`ExecutionProgram::blocks`), so the primary part is the usual writer with those atoms off. This
//! writer writes one part: the entries whose innermost block goes out in that part. Objects on
//! the way that an earlier part sent are walked for what this part adds below them. Each object
//! a fragment applies to (`ObjectLayout::anchors`) is announced as a pending part.

use crate::executor::execution::error_masking::ErrorMaskingRuntime;
use crate::executor::execution::plan::{write_cell_raw, OperationRun};
use crate::executor::operation_filter::PathSegment;
use crate::executor::projection::plan::layout::{EntryKind, FieldLayout, ObjectLayout, NO_DUP};
use crate::executor::projection::response::{
    entry_key, explained, failed_places, object_type, put, valid_enum, Change, Found, Patch, W,
};
use crate::executor::response::graphql_error::{GraphQLError, GraphQLErrorPathSegment as Seg};
use crate::executor::response::storage::Cell;
use crate::fast_exec::program::{json_string, ExecutionProgram, DEFER_ATOM, NO_FIELD};
use crate::pipeline::trie::{PathIndex, Trie};
use crate::query_planner::planner::schema::{TypeId, NONE};

/// Which incremental delivery format the client asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum IncrementalFormat {
    /// `multipart/mixed;incrementalSpec=v0.2`, also used for SSE and WebSocket.
    #[default]
    Spec,
    /// `multipart/mixed;deferSpec=20220824`
    Legacy,
}

/// An object a deferred fragment applies to: one pending part
pub(crate) struct DeferInstance {
    pub(crate) block: u32,
    /// Its path, as JSON array items with a comma before each
    pub(crate) path: Vec<u8>,
    layout: u32,
    ty: TypeId,
    first: u32,
    /// Where its object is in the rejected paths, `None` when nothing under it is
    rejected_at: Option<PathIndex>,
}

impl DeferInstance {
    /// `[…]`
    pub(crate) fn write_path_json(&self, out: &mut Vec<u8>) {
        out.push(b'[');
        if self.path.len() > 1 {
            out.extend_from_slice(&self.path[1..]);
        }
        out.push(b']');
    }
}

/// A null where the type says non-null reached the part's own object, or an object an earlier
/// part sent: the part has no data. With the nulls it found on the way
pub(crate) struct Failed<'p>(Vec<Found<'p>>);

/// What a written part found: the parts it announced, and the nulls in non-null places and
/// invalid enum values it wrote
pub(crate) struct PartWriteResult<'p> {
    pub(crate) announced_parts: Vec<DeferInstance>,
    pub(crate) nulls: Vec<Found<'p>>,
}

/// The primary part's `data`
/// `patches`: what plugins changed in it
pub(crate) fn primary<'p>(
    run: &OperationRun<'p, '_>,
    rejected: Option<&Trie>,
    patches: Option<&Patch>,
    out: &mut Vec<u8>,
) -> PartWriteResult<'p> {
    let mut w = PartWriter::new(run, rejected, NONE, Vec::new());
    if patches.is_some_and(|p| matches!(p.change, Some(Change::Null))) {
        out.extend_from_slice(b"null");
        return w.done();
    }
    match run.root {
        Cell::Object { first, .. } => {
            let (layout, ty) = (run.program.root_layout, run.program.root_ty);
            let at = rejected.map(|_| PathIndex::root());
            let written = if rejected.is_some() || patches.is_some() {
                w.object::<true>(layout, ty, first, at, patches, 0, out)
            } else {
                w.object::<false>(layout, ty, first, None, None, 0, out)
            };
            if written == W::Null {
                out.extend_from_slice(b"null");
            }
        }
        _ => out.extend_from_slice(b"null"),
    }
    w.done()
}

/// The changes under `path`, an instance's path (JSON items, a comma before each). Response
/// keys are names, so they have no escapes.
fn patch_at<'a>(patches: &'a Patch, path: &[u8]) -> Option<&'a Patch> {
    let mut node = patches;
    for item in path.split(|&b| b == b',').skip(1) {
        node = match item {
            [b'"', key @ .., b'"'] => node.key(std::str::from_utf8(key).ok()?)?,
            digits => node.index(std::str::from_utf8(digits).ok()?.parse().ok()?)?,
        };
    }
    Some(node)
}

/// A deferred part's `data`, its object's fields
/// `patches`: what plugins changed in the primary part, from the root. `path`: a buffer for the
/// writer's path, kept between parts
pub(crate) fn part<'p>(
    run: &OperationRun<'p, '_>,
    rejected: Option<&Trie>,
    patches: Option<&Patch>,
    at: &DeferInstance,
    path: &mut Vec<u8>,
    out: &mut Vec<u8>,
) -> Result<PartWriteResult<'p>, Failed<'p>> {
    let mut buf = std::mem::take(path);
    buf.clear();
    buf.extend_from_slice(&at.path);
    let mut w = PartWriter::new(run, rejected, at.block, buf);
    let patch = patches.and_then(|p| patch_at(p, &at.path));
    let mark = out.len();
    let written = if rejected.is_some() || patch.is_some() {
        w.object::<true>(at.layout, at.ty, at.first, at.rejected_at, patch, 0, out)
    } else {
        w.object::<false>(at.layout, at.ty, at.first, None, None, 0, out)
    };
    *path = std::mem::take(&mut w.path);
    if written == W::Null {
        out.truncate(mark);
        return Err(Failed(w.nulls));
    }
    Ok(w.done())
}

/// A bit per repeated key of an object. More than 64 of them: a bit per key in a vector (rare,
/// so it allocates)
struct WrittenKeys {
    word: u64,
    wide: Vec<u64>,
}

impl WrittenKeys {
    fn new(dups: u16) -> Self {
        let wide = if dups > 64 {
            vec![0u64; (dups as usize).div_ceil(64)]
        } else {
            Vec::new()
        };
        WrittenKeys { word: 0, wide }
    }

    fn has(&self, d: usize) -> bool {
        let word = if self.wide.is_empty() {
            self.word
        } else {
            self.wide[d / 64]
        };
        word & (1 << (d & 63)) != 0
    }

    fn set(&mut self, d: usize) {
        let word = if self.wide.is_empty() {
            &mut self.word
        } else {
            &mut self.wide[d / 64]
        };
        *word |= 1 << (d & 63);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldDelivery {
    /// This part writes it
    Owned,
    /// An earlier part wrote it: an object is walked for what this part adds under it
    Sent,
    Skip,
}

struct PartWriter<'r, 'p, 's> {
    run: &'r OperationRun<'p, 's>,
    /// Fields written as null whatever the run has: authorization's and plugin filters'
    rejected: Option<&'r Trie<'r>>,
    /// The part being written, `NONE` for the primary one
    ctx: u32,
    path: Vec<u8>,
    found: Vec<DeferInstance>,
    /// Entries this part wrote so far
    owned: usize,
    nulls: Vec<Found<'p>>,
    /// Per null: the depth of the last object that added to it, and whether it has its field.
    /// The ones still below the object being written are at the end
    open: Vec<(u16, bool)>,
    /// The next null is one a plugin or authorization put there: not this writer's to explain
    forced: bool,
}

impl<'r, 'p, 's> PartWriter<'r, 'p, 's> {
    fn new(
        run: &'r OperationRun<'p, 's>,
        rejected: Option<&'r Trie<'r>>,
        ctx: u32,
        path: Vec<u8>,
    ) -> Self {
        PartWriter {
            run,
            rejected,
            ctx,
            path,
            found: Vec::new(),
            owned: 0,
            nulls: Vec::new(),
            open: Vec::new(),
            forced: false,
        }
    }

    fn done(self) -> PartWriteResult<'p> {
        PartWriteResult {
            announced_parts: self.found,
            nulls: self.nulls,
        }
    }

    /// A null starts here, `bad_enum` when it's an enum value the schema doesn't have
    fn origin(&mut self, non_null: bool, bad_enum: bool) {
        let forced = std::mem::take(&mut self.forced);
        if (non_null && !forced) || bad_enum {
            self.record(bad_enum);
        }
    }

    #[cold]
    fn record(&mut self, bad_enum: bool) {
        let path = self
            .path
            .split(|&b| b == b',')
            .skip(1)
            .map(|item| match item {
                [b'"', key @ .., b'"'] => Seg::String(String::from_utf8_lossy(key).into()),
                digits => {
                    Seg::Index(std::str::from_utf8(digits).map_or(0, |d| d.parse().unwrap_or(0)))
                }
            })
            .collect();
        // the field and the objects it's in come on the way back up
        self.nulls.push(Found {
            path,
            field: None,
            objects: Vec::new(),
        });
        self.open.push((u16::MAX, bad_enum));
    }

    /// A null under field `name` of the object at `depth` (its first cell `first`) came back up:
    /// the ones still open get the object, and the field when it's the one they started in
    #[cold]
    fn up(&mut self, depth: u16, ty: TypeId, name: &'p str, first: u32) {
        for (i, o) in self.open.iter_mut().enumerate().rev() {
            if o.0 <= depth {
                break;
            }
            o.0 = depth;
            let f = &mut self.nulls[i];
            if !o.1 {
                o.1 = true;
                f.field = Some((ty, name));
            }
            f.objects.push(first);
        }
    }

    /// Whether part `o` went out before this one: the primary part, or a part this one is
    /// nested in
    fn is_ancestor_part(&self, candidate_part: u32) -> bool {
        if self.ctx == NONE {
            return false;
        }
        if candidate_part == NONE {
            return true;
        }
        let blocks = &self.run.program.blocks;
        let mut b = blocks[self.ctx as usize].parent;
        while b != NONE {
            if b == candidate_part {
                return true;
            }
            b = blocks[b as usize].parent;
        }
        false
    }

    /// The part condition `cond`'s fields go out in, `None` when its variables don't hold
    fn delivery_part(&self, cond: u32) -> Option<u32> {
        if cond == 0 {
            return Some(NONE);
        }
        let s = &self.run.buffers;
        if !s.cond_vars[cond as usize] {
            return None;
        }
        let b = self.run.program.cond_block[cond as usize];
        Some(if b == NONE {
            NONE
        } else {
            s.effective_blocks[b as usize]
        })
    }

    fn field_delivery(&self, e: &FieldLayout, ty: TypeId) -> FieldDelivery {
        let program = self.run.program;
        if e.type_guard != 0
            && program.guards[e.type_guard as usize]
                .binary_search(&ty)
                .is_err()
        {
            return FieldDelivery::Skip;
        }
        match self.delivery_part(e.cond) {
            Some(o) if o == self.ctx => FieldDelivery::Owned,
            Some(o) if self.is_ancestor_part(o) => FieldDelivery::Sent,
            _ => FieldDelivery::Skip,
        }
    }

    /// The fragments in `l` that make parts nested right in this one
    fn announce(
        &mut self,
        l: &ObjectLayout,
        layout: u32,
        ty: TypeId,
        first: u32,
        at: Option<PathIndex>,
    ) {
        let program = self.run.program;
        let s = &self.run.buffers;
        for a in l.anchors.iter() {
            if a.types != 0 && program.guards[a.types as usize].binary_search(&ty).is_err() {
                continue;
            }
            if a.cond != 0 && !s.cond_vars[a.cond as usize] {
                continue;
            }
            let b = a.block;
            if s.effective_blocks[b as usize] != b {
                continue;
            }
            let parent = program.blocks[b as usize].parent;
            let parent = if parent == NONE {
                NONE
            } else {
                s.effective_blocks[parent as usize]
            };
            // one per object, even when the fragment shows up twice
            let dup = self.found.iter().any(|i| {
                i.block == b && i.first == first && i.path == self.path && i.layout == layout
            });
            if parent == self.ctx && !dup {
                self.found.push(DeferInstance {
                    block: b,
                    path: self.path.clone(),
                    layout,
                    ty,
                    first,
                    rejected_at: at,
                });
            }
        }
    }

    /// `at`: where the object is in the rejected paths, `None` when nothing under it is
    /// `CHANGED`: rejected fields or plugin changes to follow, the usual write has neither and
    /// skips their checks
    // the writer's state as arguments: one call per value, a struct would cost more
    #[allow(clippy::too_many_arguments)]
    fn object<const CHANGED: bool>(
        &mut self,
        layout: u32,
        ty: TypeId,
        first: u32,
        at: Option<PathIndex>,
        // what plugins changed under this object
        patch: Option<&Patch>,
        depth: u16,
        out: &mut Vec<u8>,
    ) -> W {
        let program: &'p crate::fast_exec::program::ExecutionProgram = self.run.program;
        let l: &'p ObjectLayout = &program.layouts[layout as usize];
        let mark = out.len();
        let found_mark = self.found.len();
        if !l.anchors.is_empty() {
            self.announce(l, layout, ty, first, at);
        }
        // a fragment segment names the object's own type, same as the plain writer
        let typed = match (self.rejected, at) {
            (Some(trie), Some(at)) if CHANGED => trie
                .find_segment_at_position(at, PathSegment::Fragment(self.run.schema.type_name(ty)))
                .map(|(i, _)| i),
            _ => None,
        };
        // keys an earlier part wrote at some place, and keys written here
        let mut sent = WrittenKeys::new(l.duplicate_slot_count);
        let mut written = WrittenKeys::new(l.duplicate_slot_count);
        let mut dirty = false;
        if self.ctx != NONE && l.duplicate_slot_count > 0 {
            // only what an earlier part has for sure: no type condition or variable on it
            for e in l
                .entries
                .iter()
                .filter(|e| e.duplicate_slot != NO_DUP && e.type_guard == 0)
            {
                let plain = program.conds[e.cond as usize]
                    .iter()
                    .all(|a| a.0 >= DEFER_ATOM);
                if plain && self.field_delivery(e, ty) == FieldDelivery::Sent {
                    sent.set(e.duplicate_slot as usize);
                }
            }
        }
        for (n, e) in l.entries.iter().enumerate() {
            let status = self.field_delivery(e, ty);
            if status == FieldDelivery::Skip {
                continue;
            }
            if e.duplicate_slot != NO_DUP {
                let d = e.duplicate_slot as usize;
                if status == FieldDelivery::Owned && sent.has(d) || written.has(d) {
                    continue;
                }
                written.set(d);
            }
            if status == FieldDelivery::Sent && e.kind != EntryKind::Object {
                continue;
            }
            let key_mark = out.len();
            let before = self.owned;
            match &e.long_key {
                Some(k) => out.extend_from_slice(k),
                None => out.extend_from_slice(&e.key[..e.key_len as usize]),
            }
            if e.kind == EntryKind::Typename {
                out.push(b'"');
                out.extend_from_slice(self.run.schema.type_name(ty).as_bytes());
                out.push(b'"');
                self.owned += 1;
                continue;
            }
            let mut cell = if e.cell_index == NO_FIELD {
                Cell::Missing
            } else {
                self.run.arena.cells[(first + e.cell_index as u32) as usize]
            };
            let mut below = None;
            let mut forced = false;
            if let (true, Some(trie), Some(at)) = (CHANGED, self.rejected, at) {
                for pos in [Some(at), typed].into_iter().flatten() {
                    match trie.find_segment_at_position(pos, PathSegment::Field(entry_key(e))) {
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
            if let Some(p) = patch.filter(|_| CHANGED).and_then(|p| p.key(entry_key(e))) {
                match &p.change {
                    Some(Change::Null) => {
                        cell = Cell::Missing;
                        forced = true;
                    }
                    // only scalars change, an earlier part's aren't written again
                    Some(Change::Json(json)) if status == FieldDelivery::Owned => {
                        out.extend_from_slice(json);
                        self.owned += 1;
                        continue;
                    }
                    Some(Change::Json(_)) => {}
                    None => changed = Some(p),
                }
            }
            let path_mark = self.path.len();
            self.path.extend_from_slice(b",");
            json_string(&mut self.path, entry_key(e));
            self.forced = forced;
            let result = self.value::<CHANGED>(
                e,
                cell,
                0,
                status == FieldDelivery::Sent,
                below,
                changed,
                depth + 1,
                out,
            );
            self.path.truncate(path_mark);
            if result != W::Clean {
                self.up(depth, ty, l.field_name(n, e), first);
                if result == W::Null {
                    out.truncate(mark);
                    self.found.truncate(found_mark);
                    return W::Null;
                }
                dirty = true;
            }
            match status {
                FieldDelivery::Owned => self.owned += 1,
                // nothing of this part under it
                _ if self.owned == before => out.truncate(key_mark),
                _ => {}
            }
        }
        if out.len() == mark {
            out.push(b'{');
        } else {
            out[mark] = b'{';
        }
        out.push(b'}');
        if dirty {
            W::Dirty
        } else {
            W::Clean
        }
    }

    /// `sent`: an earlier part wrote this value, a null under it can't stop here. `at`: where
    /// it is in the rejected paths
    // the writer's state as arguments: one call per value, a struct would cost more
    #[allow(clippy::too_many_arguments)]
    fn value<const CHANGED: bool>(
        &mut self,
        e: &FieldLayout,
        cell: Cell,
        level: u8,
        sent: bool,
        at: Option<PathIndex>,
        patch: Option<&Patch>,
        depth: u16,
        out: &mut Vec<u8>,
    ) -> W {
        let non_null = !sent && e.non_null_mask & (1 << level) != 0;
        // a null written here, `below` when it came up from under it: a nullable place still
        // has errors under it then
        let null = |out: &mut Vec<u8>, below: bool| {
            out.extend_from_slice(b"null");
            match (non_null, below) {
                (true, _) => W::Null,
                (false, true) => W::Dirty,
                (false, false) => W::Clean,
            }
        };
        // a null that starts here, not one coming up from below. Only a non-null one gets
        // recorded
        let start = |w: &mut Self, out: &mut Vec<u8>| {
            w.origin(non_null, false);
            null(out, false)
        };
        match cell {
            Cell::Missing | Cell::Null => start(self, out),
            Cell::List { start: first, len } if level < e.list_depth => {
                let mark = out.len();
                let mut dirty = false;
                out.push(b'[');
                for i in 0..len {
                    if i > 0 {
                        out.push(b',');
                    }
                    let mut item = self.run.arena.items[(first + i) as usize];
                    let mut changed = None;
                    if let Some(p) = patch.filter(|_| CHANGED).and_then(|p| p.index(i)) {
                        match &p.change {
                            Some(Change::Null) => {
                                item = Cell::Missing;
                                self.forced = true;
                            }
                            Some(Change::Json(json)) if !sent => {
                                out.extend_from_slice(json);
                                continue;
                            }
                            Some(Change::Json(_)) => {}
                            None => changed = Some(p),
                        }
                    }
                    let path_mark = self.path.len();
                    self.path.push(b',');
                    self.path
                        .extend_from_slice(itoa::Buffer::new().format(i).as_bytes());
                    let result =
                        self.value::<CHANGED>(e, item, level + 1, sent, at, changed, depth, out);
                    self.path.truncate(path_mark);
                    match result {
                        W::Clean => {}
                        W::Dirty => dirty = true,
                        W::Null if sent => return W::Null,
                        W::Null => {
                            out.truncate(mark);
                            return null(out, true);
                        }
                    }
                }
                out.push(b']');
                if dirty {
                    W::Dirty
                } else {
                    W::Clean
                }
            }
            _ if level < e.list_depth => start(self, out),
            Cell::Object { class, first } if e.kind == EntryKind::Object => {
                let Some((layout, ty)) = object_type(self.run, e, class, first) else {
                    return start(self, out);
                };
                let mark = out.len();
                match self.object::<CHANGED>(layout, ty, first, at, patch, depth, out) {
                    W::Null if !sent => {
                        out.truncate(mark);
                        null(out, true)
                    }
                    written => written,
                }
            }
            Cell::Raw(_) if e.kind == EntryKind::Enum => {
                if valid_enum(self.run, e, cell) {
                    write_cell_raw(&self.run.arena, cell, out);
                    W::Clean
                } else {
                    self.origin(non_null, true);
                    null(out, true)
                }
            }
            Cell::Raw(span) if e.kind == EntryKind::Scalar && level == e.list_depth => {
                put(out, self.run.arena.json(span));
                W::Clean
            }
            Cell::List { .. } if e.kind == EntryKind::Scalar => {
                write_cell_raw(&self.run.arena, cell, out);
                W::Clean
            }
            Cell::Object { .. } | Cell::List { .. } => start(self, out),
            _ if e.kind == EntryKind::Object => start(self, out),
            _ => {
                write_cell_raw(&self.run.arena, cell, out);
                W::Clean
            }
        }
    }
}

const NULL_ERROR: &str = "Cannot return null for non-nullable field.";

/// An announced part that hasn't gone out, with the errors that go with it
struct Pending {
    id: u32,
    at: DeferInstance,
    errors: Vec<GraphQLError>,
}

/// A part going out: `None` data when it went null
/// A part going out: where its data is in the step's buffer, `None` when it went null
type Delivered = (Pending, Option<std::ops::Range<usize>>);

/// An incremental response between its parts: what's announced and not out yet, and the errors
/// waiting for their part.
pub(crate) struct Incremental<'a> {
    format: IncrementalFormat,
    /// Fields written as null whatever the run has: authorization's and plugin filters'
    pub(crate) rejected: Option<&'a Trie<'a>>,
    /// What plugins changed in the primary part's data: later parts follow it too
    patches: Option<Patch>,
    /// The parts' data of a step, then the writer's path: kept, so a part allocates nothing
    datas: Vec<u8>,
    path: Vec<u8>,
    pub(crate) primary_sent: bool,
    /// Merges `extensions` bodies into a part's `extensions` (true for the primary part)
    pub(crate) merge: Option<&'a Merge<'a>>,
    /// Bodies with `extensions` per part, and how many of the run's are taken
    extensions: Vec<Vec<(bytes::Bytes, u32, u32)>>,
    extensions_seen: usize,
    pending: Vec<Pending>,
    next_id: u32,
    /// Errors per part they came from (the primary's first, then block `b`'s at `b + 1`)
    errors: Vec<Vec<GraphQLError>>,
    /// Per part, the step it was first seen ready at: parts ready at the same step go out
    /// together
    ready_at: Vec<u64>,
    steps: u64,
    /// Errors of the parts out so far
    pub(crate) error_count: usize,
    /// Masking, applied as errors go out (after the plugins' hooks saw them)
    pub(crate) masking: Option<&'a ErrorMaskingRuntime>,
    /// Takes the errors as they go out, before masking (the span and the error metric)
    pub(crate) record: Option<&'a Record<'a>>,
}

/// What `Incremental::record` calls with the errors going out
pub(crate) type Record<'a> = dyn Fn(&[GraphQLError]) + Sync + 'a;

/// Where part `p` (a block, `NONE` for the primary part) keeps things
fn slot(p: u32) -> usize {
    if p == NONE {
        0
    } else {
        p as usize + 1
    }
}

/// Where plugins get a say, see `Incremental::step`
pub(crate) struct Hooks<'h, 'p> {
    /// Before the primary part goes out, with the run (plugins read its primary data), the
    /// part's errors and `extensions` (empty for none), and whether more parts come. Gives the
    /// run back, with the errors and extensions to write and what plugins changed in the data,
    /// `None` when a plugin answered instead: then nothing more goes out
    #[allow(clippy::type_complexity)]
    pub(crate) primary: &'h mut (dyn FnMut(
        &mut OperationRun<'p, 'p>,
        Vec<GraphQLError>,
        Vec<u8>,
        bool,
    ) -> Option<(Vec<GraphQLError>, Vec<u8>, Option<Patch>)>
                 + Send),
    /// A later part's errors, before they're written
    pub(crate) errors: &'h mut (dyn FnMut(Vec<GraphQLError>) -> Vec<GraphQLError> + Send),
}

pub(crate) type Merge<'a> = dyn Fn(&[(bytes::Bytes, u32, u32)], bool) -> Vec<u8> + Send + Sync + 'a;

impl<'a> Incremental<'a> {
    /// `errors`: the primary part's from before the run (authorization's)
    pub(crate) fn new(format: IncrementalFormat, blocks: usize, errors: Vec<GraphQLError>) -> Self {
        let mut all = vec![Vec::new(); blocks + 1];
        all[0] = errors;
        Incremental {
            format,
            rejected: None,
            patches: None,
            datas: Vec::new(),
            path: Vec::new(),
            merge: None,
            extensions: vec![Vec::new(); blocks + 1],
            extensions_seen: 0,
            primary_sent: false,
            pending: Vec::new(),
            next_id: 0,
            errors: all,
            ready_at: vec![u64::MAX; blocks + 1],
            steps: 0,
            error_count: 0,
            masking: None,
            record: None,
        }
    }

    /// Are parts still to come?
    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// `errors` as they go out: recorded as they are, then masked
    fn going_out(&self, errors: &mut [GraphQLError]) {
        if let Some(record) = self.record.filter(|_| !errors.is_empty()) {
            record(errors);
        }
        if let Some(masking) = self.masking {
            errors.iter_mut().for_each(|error| masking.apply(error));
        }
    }

    /// The part request `r`'s data goes out in
    fn part_of_request(run: &OperationRun, r: u32) -> u32 {
        let program = run.program;
        match program.block_requests.iter().find(|p| p.0 == r) {
            Some(&(_, b)) => run.buffers.effective_blocks[b as usize],
            None => NONE,
        }
    }

    /// Takes the errors the run collected since the last call, they came with request `last`
    pub(crate) fn take_errors(&mut self, run: &mut OperationRun, last: Option<u32>) {
        if run.buffers.errors.is_empty() {
            return;
        }
        let bytes = std::mem::take(&mut run.buffers.errors);
        run.buffers.error_count = 0;
        let mut array = Vec::with_capacity(bytes.len() + 2);
        array.push(b'[');
        array.extend_from_slice(bytes.strip_prefix(b",").unwrap_or(&bytes));
        array.push(b']');
        let list: Vec<GraphQLError> = sonic_rs::from_slice(&array).unwrap_or_default();
        let part = last.map_or(NONE, |r| Self::part_of_request(run, r));
        self.errors[slot(part)].extend(list);
    }

    /// Takes the bodies with `extensions` the run has since the last call, they came with
    /// request `last`
    pub(crate) fn take_extensions(
        &mut self,
        run: &OperationRun,
        last: Option<u32>,
        bodies: &[(bytes::Bytes, u32, u32)],
    ) {
        if bodies.len() <= self.extensions_seen {
            return;
        }
        let part = last.map_or(NONE, |r| Self::part_of_request(run, r));
        self.extensions[slot(part)].extend_from_slice(&bodies[self.extensions_seen..]);
        self.extensions_seen = bodies.len();
    }

    /// Part `p`'s `extensions` member, with its comma
    fn write_extensions(&mut self, p: u32, out: &mut Vec<u8>) {
        let bodies = std::mem::take(&mut self.extensions[slot(p)]);
        let Some(merge) = self.merge else { return };
        let merged = merge(&bodies, p == NONE);
        if !merged.is_empty() {
            out.extend_from_slice(b",\"extensions\":");
            out.extend_from_slice(&merged);
        }
    }

    /// Per part, whether a request it waits for isn't done
    fn busy(run: &OperationRun) -> Vec<bool> {
        let program = run.program;
        let mut busy = vec![false; program.blocks.len() + 1];
        let mut deferred = vec![false; program.requests.len()];
        for &(r, b) in program.block_requests.iter() {
            deferred[r as usize] = true;
            if !run.is_request_finished(r) {
                busy[slot(run.buffers.effective_blocks[b as usize])] = true;
            }
        }
        busy[0] |= (0..program.requests.len() as u32)
            .any(|r| !deferred[r as usize] && !run.is_request_finished(r));
        busy
    }

    /// The payloads that can go out now, into `out`. True once the last one is out.
    pub(crate) fn step<'p>(
        &mut self,
        run: &mut OperationRun<'p, 'p>,
        mut hooks: Option<Hooks<'_, 'p>>,
        out: &mut Vec<Vec<u8>>,
    ) -> bool {
        let busy = Self::busy(run);
        for (at, busy) in self.ready_at.iter_mut().zip(&busy) {
            if !busy && *at == u64::MAX {
                *at = self.steps;
            }
        }
        self.steps += 1;
        if !self.primary_sent {
            if busy[0] {
                return false;
            }
            run.ensure_root();
            let Some(body) = self.primary(run, hooks.as_mut()) else {
                self.pending.clear();
                return true;
            };
            out.push(body);
            self.primary_sent = true;
            if self.pending.is_empty() {
                return true;
            }
        }
        // the parts that got ready first, all of them in one payload
        loop {
            let first = self
                .pending
                .iter()
                .map(|p| self.ready_at[slot(p.at.block)])
                .min();
            let Some(first) = first.filter(|&at| at != u64::MAX) else {
                return false;
            };
            let ready: Vec<Pending> = {
                let (ready, waiting) = std::mem::take(&mut self.pending)
                    .into_iter()
                    .partition(|p| self.ready_at[slot(p.at.block)] == first);
                self.pending = waiting;
                ready
            };
            out.push(self.later(run, ready, hooks.as_mut()));
            if self.pending.is_empty() {
                return true;
            }
        }
    }

    /// The errors waiting for a fragment that can't go out anymore: neither it nor a fragment
    /// it's in has a pending part (its object went null, or wasn't there). They go with the
    /// payload that's being written
    fn orphans(&mut self, run: &OperationRun) -> Vec<GraphQLError> {
        let blocks = &run.program.blocks;
        let mut out = Vec::new();
        for b in 0..blocks.len() as u32 {
            if self.errors[slot(b)].is_empty() {
                continue;
            }
            let mut at = b;
            while at != NONE && !self.pending.iter().any(|p| p.at.block == at) {
                at = blocks[at as usize].parent;
            }
            if at == NONE {
                out.append(&mut self.errors[slot(b)]);
            }
        }
        out
    }

    /// Gives the parts one written part found their ids, a fragment's objects together
    fn announce(&mut self, mut found: Vec<DeferInstance>) {
        found.sort_by_key(|i| i.block);
        for at in found {
            self.pending.push(Pending {
                id: self.next_id,
                at,
                errors: Vec::new(),
            });
            self.next_id += 1;
        }
    }

    /// How much of `path` part `part`'s selection has, from the object of `layout`: its keys,
    /// list indexes on the way counted
    fn matched_len(run: &OperationRun, layout: u32, part: u32, path: &[Seg]) -> usize {
        let program = run.program;
        let w = PartWriter::new(run, None, part, Vec::new());
        let mut layout = Some(layout);
        let mut matched = 0;
        for (n, segment) in path.iter().enumerate() {
            if let Seg::String(key) = segment {
                let Some(l) = layout else { break };
                let found = program.layouts[l as usize].entries.iter().find(|e| {
                    entry_key(e) == key
                        && match w.delivery_part(e.cond) {
                            Some(o) if o == part => true,
                            Some(o) => w.is_ancestor_part(o) && e.kind == EntryKind::Object,
                            None => false,
                        }
                });
                let Some(e) = found else { break };
                layout = (e.kind == EntryKind::Object)
                    .then(|| &program.children[e.child as usize])
                    .filter(|c| c.ty != NONE)
                    .map(|c| c.layout);
            }
            matched = n + 1;
        }
        matched
    }

    /// How much of `error`'s path pending part `p` has, `None` when the path doesn't go
    /// through its object
    fn matched(run: &OperationRun, p: &DeferInstance, error: &GraphQLError) -> Option<usize> {
        let path = error_path(error)?;
        let own = p.path_values();
        let same = |a: &Seg, b: &Seg| match (a, b) {
            (Seg::String(a), Seg::String(b)) => a == b,
            (Seg::Index(a), Seg::Index(b)) => a == b,
            _ => false,
        };
        if own.len() > path.len() || own.iter().zip(path.iter()).any(|(a, b)| !same(a, b)) {
            return None;
        }
        Some(own.len() + Self::matched_len(run, p.layout, p.block, &path[own.len()..]))
    }

    /// The pending part from `from` on with more of `error`'s path than `floor`
    fn owner(
        &self,
        run: &OperationRun,
        error: &GraphQLError,
        from: usize,
        floor: usize,
    ) -> Option<(usize, usize)> {
        let mut best: Option<(usize, usize)> = None;
        for (n, p) in self.pending.iter().enumerate().skip(from) {
            if let Some(m) = Self::matched(run, &p.at, error) {
                if m > best.map_or(floor, |(_, b)| b) {
                    best = Some((n, m));
                }
            }
        }
        best
    }

    fn primary<'p>(
        &mut self,
        run: &mut OperationRun<'p, 'p>,
        hooks: Option<&mut Hooks<'_, 'p>>,
    ) -> Option<Vec<u8>> {
        let mut body = b"{\"data\":".to_vec();
        let mut extensions = Vec::new();
        self.write_extensions(NONE, &mut extensions);
        let errors = std::mem::take(&mut self.errors[0]);
        let Some(hooks) = hooks else {
            let written = primary(run, self.rejected, None, &mut body);
            let nulls = self.null_errors(run, written.nulls, &[&errors]);
            self.announce(written.announced_parts);
            let mut errors = errors;
            errors.append(&mut self.orphans(run));
            let mut errors = self.route(run, errors);
            errors.extend(nulls);
            return Some(self.finish_primary(run, body, errors, &extensions));
        };
        // the hooks run before the part is written, so what they change in the data is
        // written once. They get this part's errors: not those a later part's fields cover more
        // of, those go with that part
        let (later, own): (Vec<_>, Vec<_>) = errors
            .into_iter()
            .partition(|error| Self::later_part_has(run, error));
        let own = own
            .into_iter()
            .map(|mut error| {
                let floor = error_path(&error).map_or(0, |path| {
                    Self::matched_len(run, run.program.root_layout, NONE, path)
                });
                truncate_path(&mut error, floor);
                error
            })
            .collect();
        let members = extensions
            .strip_prefix(b",\"extensions\":")
            .unwrap_or_default()
            .to_vec();
        // more parts come when a fragment is deferred, like the run plans it
        let has_next = run
            .buffers
            .effective_blocks
            .iter()
            .enumerate()
            .any(|(b, &e)| e == b as u32);
        let (mut errors, members, patches) = (hooks.primary)(run, own, members, has_next)?;
        self.patches = patches;
        let written = primary(run, self.rejected, self.patches.as_ref(), &mut body);
        let nulls = self.null_errors(run, written.nulls, &[&errors, &later]);
        self.announce(written.announced_parts);
        // a later part's error whose object a plugin nulled stays here, like errors under a
        // null do. Those and null errors didn't go through the hooks: `on_graphql_error` then
        let mut later = later;
        later.append(&mut self.orphans(run));
        let mut left = self.route(run, later);
        left.extend(nulls);
        if !left.is_empty() {
            errors.extend((hooks.errors)(left));
        }
        extensions.clear();
        if !members.is_empty() {
            extensions.extend_from_slice(b",\"extensions\":");
            extensions.extend_from_slice(&members);
        }
        Some(self.finish_primary(run, body, errors, &extensions))
    }

    /// The errors for the nulls a part found: each invalid enum value, and the nulls no error
    /// explains (`own`, the errors still waiting for any part, or a failed request)
    fn null_errors(
        &self,
        run: &OperationRun,
        found: Vec<Found>,
        own: &[&[GraphQLError]],
    ) -> Vec<GraphQLError> {
        if found.is_empty() {
            return Vec::new();
        }
        let waiting = self.errors.iter().map(|e| &e[..]);
        let pending = self.pending.iter().map(|p| &p.errors[..]);
        let paths: Vec<&[Seg]> = own
            .iter()
            .copied()
            .chain(waiting)
            .chain(pending)
            .flatten()
            .filter_map(error_path)
            .collect();
        let failed = failed_places(run);
        found
            .iter()
            .filter(|f| {
                f.field.is_none() || !explained(&f.path, f.objects.iter().copied(), &paths, &failed)
            })
            .map(|f| f.error(run))
            .collect()
    }

    /// Gives errors on fields a pending part delivers to that part, gives back the others with
    /// their paths cut to what this part has
    fn route(&mut self, run: &OperationRun, errors: Vec<GraphQLError>) -> Vec<GraphQLError> {
        let mut own = Vec::new();
        for mut error in errors {
            let floor = error_path(&error).map_or(0, |path| {
                Self::matched_len(run, run.program.root_layout, NONE, path)
            });
            match self.owner(run, &error, 0, floor) {
                Some((n, m)) => {
                    truncate_path(&mut error, m);
                    self.pending[n].errors.push(error);
                }
                None => {
                    truncate_path(&mut error, floor);
                    own.push(error);
                }
            }
        }
        own
    }

    /// Whether a deferred fragment's fields have more of `error`'s path than the primary
    /// part's: the error goes with a later part. From the selection only, the data isn't
    /// written yet
    fn later_part_has(run: &OperationRun, error: &GraphQLError) -> bool {
        let Some(path) = error_path(error) else {
            return false;
        };
        let root = run.program.root_layout;
        let floor = Self::matched_len(run, root, NONE, path);
        (0..run.buffers.effective_blocks.len() as u32)
            .filter(|&b| run.buffers.effective_blocks[b as usize] == b)
            .any(|b| Self::matched_len(run, root, b, path) > floor)
    }

    /// The primary part's payload after its `data`
    fn finish_primary(
        &mut self,
        run: &OperationRun,
        mut body: Vec<u8>,
        mut errors: Vec<GraphQLError>,
        extensions: &[u8],
    ) -> Vec<u8> {
        self.going_out(&mut errors);
        write_errors(&mut body, &errors);
        self.error_count += errors.len();
        body.extend_from_slice(extensions);
        if self.format == IncrementalFormat::Spec && !self.pending.is_empty() {
            body.push(b',');
            write_pending(run, &self.pending, &mut body);
        }
        // a v0.2 response that's one payload after all has no `hasNext`, the spec says so
        if !self.pending.is_empty() || self.format == IncrementalFormat::Legacy {
            write_has_next(&mut body, !self.pending.is_empty());
        }
        body.push(b'}');
        body
    }

    /// A payload with the parts in `ready`, and the parts they announce
    fn later(
        &mut self,
        run: &OperationRun,
        ready: Vec<Pending>,
        hooks: Option<&mut Hooks<'_, '_>>,
    ) -> Vec<u8> {
        // errors from the fetches of these parts: to the one with most of the path, else the
        // first of its fragment
        let mut ready = ready;
        for n in 0..ready.len() {
            let b = ready[n].at.block;
            for mut error in std::mem::take(&mut self.errors[slot(b)]) {
                let mut best = (n, 0usize);
                for (m, p) in ready.iter().enumerate().skip(n) {
                    if p.at.block != b {
                        continue;
                    }
                    if let Some(matched) = Self::matched(run, &p.at, &error) {
                        if matched > best.1 {
                            best = (m, matched);
                        }
                    }
                }
                truncate_path(&mut error, best.1);
                ready[best.0].errors.push(error);
            }
        }
        let from = self.pending.len();
        let mut delivered: Vec<Delivered> = Vec::with_capacity(ready.len());
        let mut datas = std::mem::take(&mut self.datas);
        datas.clear();
        for mut p in ready {
            let start = datas.len();
            let path = &mut self.path;
            match part(
                run,
                self.rejected,
                self.patches.as_ref(),
                &p.at,
                path,
                &mut datas,
            ) {
                Ok(written) => {
                    let nulls = self.null_errors(run, written.nulls, &[&p.errors]);
                    p.errors.extend(nulls);
                    let first_child = self.pending.len();
                    self.announce(written.announced_parts);
                    // errors on what a nested part delivers go with that part
                    let mut kept = Vec::new();
                    for mut error in std::mem::take(&mut p.errors) {
                        let floor = Self::matched(run, &p.at, &error).unwrap_or(0);
                        match self.owner(run, &error, first_child, floor) {
                            Some((c, m)) => {
                                truncate_path(&mut error, m);
                                self.pending[c].errors.push(error);
                            }
                            None => kept.push(error),
                        }
                    }
                    p.errors = kept;
                    delivered.push((p, Some(start..datas.len())));
                }
                Err(Failed(found)) => {
                    let nulls = self.null_errors(run, found, &[&p.errors]);
                    p.errors.extend(nulls);
                    delivered.push((p, None));
                }
            }
        }
        if let Some((p, _)) = delivered.first_mut() {
            for mut error in self.orphans(run) {
                let matched = Self::matched(run, &p.at, &error).unwrap_or(0);
                truncate_path(&mut error, matched);
                p.errors.push(error);
            }
        }
        if let Some(hooks) = hooks {
            for (p, _) in delivered.iter_mut().filter(|(p, _)| !p.errors.is_empty()) {
                p.errors = (hooks.errors)(std::mem::take(&mut p.errors));
            }
        }
        for (p, data) in delivered.iter_mut() {
            self.going_out(&mut p.errors);
            // a part that went null without an error of its own gets the generic one
            if let Some(record) = self
                .record
                .filter(|_| data.is_none() && p.errors.is_empty())
            {
                record(&[GraphQLError::from(NULL_ERROR)]);
            }
        }
        let has_next = !self.pending.is_empty();
        let mut body = b"{".to_vec();
        match self.format {
            IncrementalFormat::Spec => {
                if from < self.pending.len() {
                    write_pending(run, &self.pending[from..], &mut body);
                    body.push(b',');
                }
                let mut first = true;
                for (p, data) in &delivered {
                    let Some(data) = data else { continue };
                    let data = &datas[data.clone()];
                    if p.errors.is_empty() && data == b"{}" {
                        continue;
                    }
                    body.extend_from_slice(if first { b"\"incremental\":[" } else { b"," });
                    first = false;
                    write_id(&mut body, p.id);
                    body.extend_from_slice(b",\"data\":");
                    body.extend_from_slice(data);
                    write_errors(&mut body, &p.errors);
                    body.push(b'}');
                }
                if !first {
                    body.extend_from_slice(b"],");
                }
                body.extend_from_slice(b"\"completed\":[");
                for (n, (p, data)) in delivered.iter().enumerate() {
                    if n > 0 {
                        body.push(b',');
                    }
                    write_id(&mut body, p.id);
                    if data.is_none() {
                        write_null_errors(&p.at, &p.errors, &mut body);
                    }
                    body.push(b'}');
                }
                body.push(b']');
            }
            IncrementalFormat::Legacy => {
                body.extend_from_slice(b"\"incremental\":[");
                for (n, (p, data)) in delivered.iter().enumerate() {
                    if n > 0 {
                        body.push(b',');
                    }
                    body.extend_from_slice(b"{\"data\":");
                    let written = data.as_ref().map_or(&b"null"[..], |r| &datas[r.clone()]);
                    body.extend_from_slice(written);
                    body.extend_from_slice(b",\"path\":");
                    p.at.write_path_json(&mut body);
                    write_label(run.program, &p.at, &mut body);
                    if data.is_none() {
                        write_null_errors(&p.at, &p.errors, &mut body);
                    } else {
                        write_errors(&mut body, &p.errors);
                    }
                    body.push(b'}');
                }
                body.push(b']');
            }
        }
        for (p, data) in &delivered {
            self.error_count += p.errors.len().max(usize::from(data.is_none()));
        }
        let mut blocks: Vec<u32> = delivered.iter().map(|(p, _)| p.at.block).collect();
        blocks.dedup();
        let mut bodies = Vec::new();
        for b in blocks {
            bodies.append(&mut self.extensions[slot(b)]);
        }
        if !bodies.is_empty() {
            self.extensions[slot(delivered[0].0.at.block)] = bodies;
            self.write_extensions(delivered[0].0.at.block, &mut body);
        }
        write_has_next(&mut body, has_next);
        body.push(b'}');
        self.datas = datas;
        body
    }

    /// The payload that ends the response early (it timed out): every announced part fails
    /// with `error`, a JSON object, after the errors already in for it. The run is gone, so
    /// those can't be matched to the selection: each goes with the first part of its fragment
    /// (the first part when its fragment has none), its path cut to that part's. The plugins'
    /// hooks don't run now
    pub(crate) fn fail_pending(
        &mut self,
        program: &ExecutionProgram,
        error: &str,
    ) -> Option<Vec<u8>> {
        if self.pending.is_empty() {
            return None;
        }
        let mut pending = std::mem::take(&mut self.pending);
        for b in 0..self.errors.len() {
            let n = (pending.iter().position(|p| slot(p.at.block) == b)).unwrap_or(0);
            pending[n].errors.append(&mut self.errors[b]);
        }
        for p in &mut pending {
            let own = p.at.path_values();
            for e in &mut p.errors {
                let path = error_path(e).unwrap_or_default();
                let same = own.iter().zip(path).take_while(|(a, b)| a == b).count();
                truncate_path(e, same);
            }
            self.going_out(&mut p.errors);
        }
        let mut body = b"{".to_vec();
        match self.format {
            IncrementalFormat::Spec => {
                body.extend_from_slice(b"\"completed\":[");
                for (n, p) in pending.iter().enumerate() {
                    if n > 0 {
                        body.push(b',');
                    }
                    write_id(&mut body, p.id);
                    write_failed(&mut body, &p.errors, error);
                    body.push(b'}');
                }
            }
            IncrementalFormat::Legacy => {
                body.extend_from_slice(b"\"incremental\":[");
                for (n, p) in pending.iter().enumerate() {
                    if n > 0 {
                        body.push(b',');
                    }
                    body.extend_from_slice(b"{\"data\":null,\"path\":");
                    p.at.write_path_json(&mut body);
                    write_label(program, &p.at, &mut body);
                    write_failed(&mut body, &p.errors, error);
                    body.push(b'}');
                }
            }
        }
        body.push(b']');
        self.error_count += pending.iter().map(|p| p.errors.len() + 1).sum::<usize>();
        // the `extensions` that came in for the parts failed here go out with them
        let mut bodies = Vec::new();
        for b in 0..self.extensions.len() {
            bodies.append(&mut self.extensions[b]);
        }
        if !bodies.is_empty() {
            self.extensions[slot(pending[0].at.block)] = bodies;
            self.write_extensions(pending[0].at.block, &mut body);
        }
        write_has_next(&mut body, false);
        body.push(b'}');
        Some(body)
    }
}

impl DeferInstance {
    fn path_values(&self) -> Vec<Seg> {
        let mut json = Vec::new();
        self.write_path_json(&mut json);
        sonic_rs::from_slice(&json).unwrap_or_default()
    }
}

/// An error's path cut back to what the operation selects, none when not even its first key
/// is (a response without `@defer`: everything's in one part)
pub(crate) fn cut_to_selection(run: &OperationRun, error: &mut GraphQLError) {
    let Some(path) = error_path(error) else {
        return;
    };
    let matched = Incremental::matched_len(run, run.program.root_layout, NONE, path);
    if matched < path.len() {
        truncate_path(error, matched);
    }
}

fn error_path(error: &GraphQLError) -> Option<&[Seg]> {
    error.path.as_ref().map(|p| p.segments.as_slice())
}

/// Cuts an error's path back to its first `matched` segments, none takes it out
fn truncate_path(error: &mut GraphQLError, matched: usize) {
    if matched == 0 {
        error.path = None;
    } else if let Some(path) = error.path.as_mut() {
        path.segments.truncate(matched);
    }
}

fn write_pending(run: &OperationRun, pending: &[Pending], out: &mut Vec<u8>) {
    out.extend_from_slice(b"\"pending\":[");
    for (n, p) in pending.iter().enumerate() {
        if n > 0 {
            out.push(b',');
        }
        write_id(out, p.id);
        out.extend_from_slice(b",\"path\":");
        p.at.write_path_json(out);
        write_label(run.program, &p.at, out);
        out.push(b'}');
    }
    out.push(b']');
}

/// `{"id":"<id>"`
fn write_id(out: &mut Vec<u8>, id: u32) {
    out.extend_from_slice(b"{\"id\":\"");
    out.extend_from_slice(itoa::Buffer::new().format(id).as_bytes());
    out.push(b'"');
}

/// `errors`, then `last`, already JSON
fn write_failed(out: &mut Vec<u8>, errors: &[GraphQLError], last: &str) {
    out.extend_from_slice(b",\"errors\":[");
    for error in errors {
        let _ = sonic_rs::to_writer(&mut *out, error);
        out.push(b',');
    }
    out.extend_from_slice(last.as_bytes());
    out.push(b']');
}

fn write_errors(out: &mut Vec<u8>, errors: &[GraphQLError]) {
    if errors.is_empty() {
        return;
    }
    out.extend_from_slice(b",\"errors\":");
    let _ = sonic_rs::to_writer(&mut *out, errors);
}

/// The errors of a part that went null, a generic one when it has none of its own
fn write_null_errors(i: &DeferInstance, errors: &[GraphQLError], out: &mut Vec<u8>) {
    if !errors.is_empty() {
        return write_errors(out, errors);
    }
    out.extend_from_slice(b",\"errors\":[{\"message\":");
    json_string(out, NULL_ERROR);
    out.extend_from_slice(b",\"path\":");
    i.write_path_json(out);
    out.extend_from_slice(b"}]");
}

fn write_label(program: &ExecutionProgram, i: &DeferInstance, out: &mut Vec<u8>) {
    if let Some(label) = &program.blocks[i.block as usize].label {
        out.extend_from_slice(b",\"label\":");
        json_string(out, label);
    }
}

fn write_has_next(out: &mut Vec<u8>, has_next: bool) {
    out.extend_from_slice(if has_next {
        b",\"hasNext\":true"
    } else {
        b",\"hasNext\":false"
    });
}
