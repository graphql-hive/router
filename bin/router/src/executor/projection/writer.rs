//! The response writer. It walks the client layouts from the root: per object, its concrete type
//! picks the layout, per entry a condition bit, the key, the cell. A non-null field that ends up
//! null cuts the output back to where its object started and nulls that object instead, up to
//! the nearest nullable place.
//!
//! It writes one part of the response: the primary part (the whole response without `@defer`),
//! or a deferred part. Objects on the way to a deferred part's fields that an earlier part sent
//! are walked for what this part adds below them, and each object a fragment applies to
//! (`ObjectLayout::anchors`) is announced as a part to come.
//!
//! The writer keeps the path from the root while it goes down. A null in a non-null place, or
//! an invalid enum value, is recorded with that path; the field it's in and the objects above
//! it are added on the way back up.

use crate::executor::execution::plan::OperationRun;
use crate::executor::operation_filter::PathSegment;
use crate::executor::projection::defer::{DeferInstance, PartWriteResult};
use crate::executor::projection::plan::layout::{Direct, EntryKind, FieldLayout, ObjectLayout};
use crate::executor::projection::response::{
    entry_cell, object_type, put, put_typename, write_leaf, Change, Found, Leaf, Patch, Written,
};
use crate::executor::response::graphql_error::GraphQLErrorPathSegment as Seg;
use crate::executor::response::storage::Cell;
use crate::fast_exec::program::Part;
use crate::pipeline::trie::{PathIndex, Trie};
use crate::query_planner::planner::schema::TypeId;
use std::num::NonZeroU32;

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

    /// Sets key `d`'s bit. False when it was set already.
    #[inline(always)]
    fn insert(&mut self, d: usize) -> bool {
        let word = if self.wide.is_empty() {
            &mut self.word
        } else {
            &mut self.wide[d / 64]
        };
        let bit = 1 << (d & 63);
        let new = *word & bit == 0;
        *word |= bit;
        new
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

/// A step down: into a field, or into a list's item
#[derive(Clone, Copy)]
enum Step<'p> {
    Field(&'p FieldLayout),
    Item(u32),
}

/// Where the writer is: a step on the way down from where it started, linked to the step above
/// it. The steps live in the stack frames of the walk, only a null or an announced part reads
/// them.
pub(super) struct Place<'a, 'p> {
    step: Step<'p>,
    /// The field's key, read the first time a path goes through here: reading it costs more than
    /// the step, and every item of a list that announces a part has this step in its path
    key: std::cell::Cell<Option<&'p str>>,
    /// How many steps down it is, 0 for where the writer started
    depth: usize,
    up: Option<&'a Place<'a, 'p>>,
}

impl<'a, 'p> Place<'a, 'p> {
    /// Where the writer starts. Its step isn't part of the path.
    pub(super) fn start() -> Self {
        Place {
            step: Step::Item(0),
            key: std::cell::Cell::new(None),
            depth: 0,
            up: None,
        }
    }

    #[inline(always)]
    fn down(&'a self, step: Step<'p>) -> Place<'a, 'p> {
        Place {
            step,
            key: std::cell::Cell::new(None),
            depth: self.depth + 1,
            up: Some(self),
        }
    }

    /// Adds the steps from where the writer started down to here
    fn add_to(&self, path: &mut Vec<Seg>) {
        let Some(up) = self.up else {
            return;
        };
        up.add_to(path);
        path.push(match self.step {
            Step::Item(i) => Seg::Index(i as usize),
            Step::Field(e) => {
                let key = self.key.get().unwrap_or_else(|| {
                    let key = e.response_key();
                    self.key.set(Some(key));
                    key
                });
                Seg::String(key.into())
            }
        });
    }
}

pub(super) struct PartWriter<'r, 'p, 's> {
    pub(super) run: &'r OperationRun<'p, 's>,
    /// Fields written as null whatever the run has: authorization's and plugin filters'
    rejected: Option<&'r Trie<'r>>,
    /// The part being written
    part: Part,
    /// The parts written with data before this one: (block, its object)
    went_out: Option<&'r rustc_hash::FxHashSet<(u16, u32)>>,
    /// The path from the root to the object the writer starts at, empty for the root itself
    pub(super) start: &'r [Seg],
    /// The parts nested in this one that it announced, only filled in when `announcing`
    found: Vec<DeferInstance>,
    /// Entries this part wrote so far. Only a deferred part counts them.
    owned: usize,
    /// The nulls in non-null places and the invalid enum values found so far. The ones still
    /// below the object being written are at the end.
    nulls: Vec<OpenNull<'p>>,
    /// The objects being written, from the root (where their cells start). Only kept when
    /// `announcing`.
    pub(super) objects: Vec<u32>,
    /// Announce the parts nested in this one, see `announce`. The views that plugins and the
    /// cost read don't.
    pub(super) announcing: bool,
    /// Every object gets its `__typename`, and nulls don't go up, see `typed_data`
    pub(super) cost_shape: bool,
}

/// A null the part writer found, filled in while the writer goes back up
struct OpenNull<'p> {
    found: Found<'p>,
    /// How many steps down the last object that added to it is, or the null itself before any
    /// did
    depth: usize,
    /// `found.field` won't change any more: it has been set, or the null is an invalid enum
    /// value, which has no field
    settled: bool,
}

/// Where the part writer's output and lists stood, see `PartWriter::rollback`
#[derive(Clone, Copy)]
struct Mark {
    out: usize,
    found: usize,
    nulls: usize,
    owned: usize,
}

impl<'r, 'p, 's> PartWriter<'r, 'p, 's> {
    pub(super) fn new(
        run: &'r OperationRun<'p, 's>,
        rejected: Option<&'r Trie<'r>>,
        part: Part,
        went_out: Option<&'r rustc_hash::FxHashSet<(u16, u32)>>,
    ) -> Self {
        PartWriter {
            run,
            rejected,
            part,
            went_out,
            start: &[],
            found: Vec::new(),
            owned: 0,
            nulls: Vec::new(),
            objects: Vec::new(),
            announcing: false,
            cost_shape: false,
        }
    }

    /// The nulls it found, usually none
    #[inline]
    pub(super) fn nulls(self) -> Vec<Found<'p>> {
        if self.nulls.is_empty() {
            return Vec::new();
        }
        self.nulls.into_iter().map(|n| n.found).collect()
    }

    pub(super) fn done(mut self) -> PartWriteResult<'p> {
        PartWriteResult {
            announced_parts: std::mem::take(&mut self.found),
            nulls: self.nulls(),
        }
    }

    /// A null starts here, `bad_enum` when it's an enum value the schema doesn't have. Only a
    /// null in a non-null place and an invalid enum value are recorded. The nulls that
    /// authorization and plugins put in aren't recorded: they aren't the writer's to explain.
    fn origin(&mut self, place: &Place, non_null: bool, bad_enum: bool) {
        if non_null || bad_enum {
            self.record(place, bad_enum);
        }
    }

    /// Where the output lists stand now, to go back to with `rollback`
    #[inline(always)]
    fn mark(&self, out: &[u8]) -> Mark {
        Mark {
            out: out.len(),
            found: self.found.len(),
            nulls: self.nulls.len(),
            owned: self.owned,
        }
    }

    /// Drops everything written and found since `mark`
    fn rollback(&mut self, mark: Mark, out: &mut Vec<u8>) {
        out.truncate(mark.out);
        self.found.truncate(mark.found);
        self.nulls.truncate(mark.nulls);
        self.owned = mark.owned;
    }

    /// The path from the root to `place`
    fn owned_path(&self, place: &Place) -> Vec<Seg> {
        let mut path = Vec::with_capacity(self.start.len() + place.depth);
        // even an empty one costs a call, and the primary part announces every item of a list
        if !self.start.is_empty() {
            path.extend_from_slice(self.start);
        }
        place.add_to(&mut path);
        path
    }

    #[cold]
    fn record(&mut self, place: &Place, bad_enum: bool) {
        // the field and the objects it's in come on the way back up
        self.nulls.push(OpenNull {
            found: Found {
                path: self.owned_path(place),
                field: None,
                objects: Vec::new(),
            },
            // Its own place: an object in a later item of the same list is no parent of it. With
            // `@defer` it still starts deeper than any object, and such an object's field can
            // end up in its error.
            depth: if self.announcing {
                usize::MAX
            } else {
                place.depth
            },
            settled: bad_enum,
        });
    }

    /// A null under field `name` of the object `depth` steps down (its first cell `first`)
    /// came back up: the ones still open get the object, and the field when it's the one they
    /// started in
    #[cold]
    fn up(&mut self, depth: usize, ty: TypeId, name: &'p str, first: u32) {
        for null in self.nulls.iter_mut().rev() {
            if null.depth <= depth {
                break;
            }
            null.depth = depth;
            if !null.settled {
                null.settled = true;
                null.found.field = Some((ty, name));
            }
            null.found.objects.push(first);
        }
    }

    /// Whether `candidate` went out before this part: the primary part, a part this one is
    /// nested in, or another part written before it
    pub(super) fn is_ancestor_part(&self, candidate: Part) -> bool {
        let Part::Deferred(own) = self.part else {
            return false;
        };
        let Part::Deferred(candidate) = candidate else {
            return true;
        };
        // another part written before, at an object this one is in
        if let Some(out) = self.went_out.filter(|s| !s.is_empty()) {
            if (self.objects.iter()).any(|&f| out.contains(&(candidate, f))) {
                return true;
            }
        }
        let blocks = &self.run.program.blocks;
        let mut ancestor = blocks[own as usize].parent;
        while let Part::Deferred(b) = ancestor {
            if b == candidate {
                return true;
            }
            ancestor = blocks[b as usize].parent;
        }
        false
    }

    /// The part condition `cond`'s fields go out in, `None` when its variables don't hold
    pub(super) fn delivery_part(&self, cond: Option<NonZeroU32>) -> Option<Part> {
        let Some(cond) = cond else {
            return Some(Part::Primary);
        };
        let cond = cond.get();
        let s = &self.run.buffers;
        // without `@defer` there's one part, and only `cond_ok` is filled in (error paths
        // are cut to the selection through here on every response)
        if self.run.program.blocks.is_empty() {
            return s.cond_ok[cond as usize].then_some(Part::Primary);
        }
        if !s.cond_vars[cond as usize] {
            return None;
        }
        Some(s.effective_part(self.run.program.innermost_blocks[cond as usize]))
    }

    fn field_delivery(&self, e: &FieldLayout, ty: TypeId) -> FieldDelivery {
        let program = self.run.program;
        if !e.applies_to(&program.guards, ty) {
            return FieldDelivery::Skip;
        }
        match self.delivery_part(e.cond) {
            Some(part) if part == self.part => FieldDelivery::Owned,
            Some(part) if self.is_ancestor_part(part) => FieldDelivery::Sent,
            _ => FieldDelivery::Skip,
        }
    }

    /// The fragments in `object_layout` that make parts nested right in this one
    fn announce(
        &mut self,
        place: &Place,
        object_layout: &ObjectLayout,
        layout: u32,
        ty: TypeId,
        first: u32,
        at: Option<PathIndex>,
    ) {
        let program = self.run.program;
        let s = &self.run.buffers;
        // the object's own: an earlier one is at another place, or another object
        let start = self.found.len();
        for a in object_layout.anchors.iter() {
            let guards = &program.guards;
            if a.types
                .is_some_and(|t| guards[t.get() as usize].binary_search(&ty).is_err())
            {
                continue;
            }
            if a.cond.is_some_and(|c| !s.cond_vars[c.get() as usize]) {
                continue;
            }
            let b = a.block as u16;
            if s.effective_blocks[b as usize] != Part::Deferred(b) {
                continue;
            }
            let parent = s.effective_part(program.blocks[b as usize].parent);
            // one per object, even when the fragment shows up twice
            let dup = self.found[start..].iter().any(|i| i.block == b);
            if parent == self.part && !dup {
                self.found.push(DeferInstance {
                    block: b,
                    path: self.owned_path(place),
                    layout,
                    ty,
                    first,
                    rejected_at: at,
                    objects: self.objects.clone(),
                });
            }
        }
    }

    /// Writes `data`: the root object, or `null` when a null went up to it or there's no root
    /// object. `patches`: what plugins changed in it.
    pub(super) fn root(&mut self, patches: Option<&Patch>, out: &mut Vec<u8>) {
        if patches.is_some_and(|p| matches!(p.change, Some(Change::Null))) {
            out.extend_from_slice(b"null");
            return;
        }
        let run = self.run;
        let Cell::Object { first, .. } = run.root else {
            out.extend_from_slice(b"null");
            return;
        };
        let (layout, ty) = (run.program.root_layout, run.program.root_ty);
        // plugins' changes, rejected fields, the cost shape and announcing parts take the full
        // write
        if patches.is_none()
            && self.rejected.is_none()
            && !self.cost_shape
            && !self.announcing
            && run.program.layouts[layout as usize].fixed
        {
            let mark = out.len();
            if fixed_object(run, layout, first, out).is_some() {
                return;
            }
            out.truncate(mark);
        }
        // without rejected fields or plugins' changes the writer is built without their checks
        let written = if self.rejected.is_some() || patches.is_some() {
            let at = self.rejected.map(|_| PathIndex::root());
            self.object::<true, false>(&Place::start(), layout, ty, first, at, patches, out)
        } else {
            self.object::<false, false>(&Place::start(), layout, ty, first, None, None, out)
        };
        if matches!(written, Written::Null | Written::SentNull) {
            out.extend_from_slice(b"null");
        }
    }

    /// Whether root field `e`, its cell `cell`, would make `data` null. `at`: where it is in
    /// the rejected paths. `scratch` takes what it writes.
    pub(super) fn root_field_nulls_data(
        &mut self,
        e: &'p FieldLayout,
        cell: Cell,
        at: Option<PathIndex>,
        scratch: &mut Vec<u8>,
    ) -> bool {
        scratch.clear();
        let written = if self.rejected.is_some() {
            self.value::<true, false>(&Place::start(), e, cell, 0, false, at, None, scratch)
        } else {
            self.value::<false, false>(&Place::start(), e, cell, 0, false, None, None, scratch)
        };
        written == Written::Null
    }

    /// `at`: where the object is in the rejected paths, `None` when nothing under it is.
    /// `CHANGED`: rejected fields or plugin changes to follow; the usual write has neither and
    /// skips their checks. `DEFERRED`: a deferred part, whose way down can go through fields an
    /// earlier part sent; the primary part has no such fields and skips their checks.
    // the writer's state as arguments: one call per object, a struct would cost more
    #[allow(clippy::too_many_arguments)]
    pub(super) fn object<const CHANGED: bool, const DEFERRED: bool>(
        &mut self,
        place: &Place<'_, 'p>,
        layout: u32,
        ty: TypeId,
        first: u32,
        at: Option<PathIndex>,
        // what plugins changed under this object
        patch: Option<&Patch>,
        out: &mut Vec<u8>,
    ) -> Written {
        debug_assert_eq!(DEFERRED, self.part != Part::Primary);
        let run = self.run;
        let program: &'p crate::fast_exec::program::ExecutionProgram = run.program;
        let object_layout: &'p ObjectLayout = &program.layouts[layout as usize];
        let mark = out.len();
        let found_mark = self.found.len();
        if self.announcing {
            self.objects.push(first);
            if !object_layout.anchors.is_empty() {
                self.announce(place, object_layout, layout, ty, first, at);
            }
        }
        // a fragment segment names the object's own type
        let typed = match (self.rejected, at) {
            (Some(trie), Some(at)) if CHANGED => trie
                .find_segment_at_position(at, PathSegment::Fragment(run.schema.type_name(ty)))
                .map(|(i, _)| i),
            _ => None,
        };
        if self.cost_shape {
            out.extend_from_slice(b",\"__typename\":\"");
            out.extend_from_slice(run.schema.type_name(ty).as_bytes());
            out.push(b'"');
        }
        // keys an earlier part wrote at some place, and keys written here
        let slots = object_layout.duplicate_slot_count;
        let mut sent = WrittenKeys::new(if DEFERRED { slots } else { 0 });
        let mut written = WrittenKeys::new(slots);
        let mut dirty = false;
        if DEFERRED && slots > 0 {
            // Every place of a key walks the same child, so the copy an earlier part sent is
            // the one to walk. A null under it then fails the part instead of overwriting what
            // went out.
            for e in object_layout.entries.iter() {
                let Some(slot) = e.duplicate_slot() else {
                    continue;
                };
                if self.field_delivery(e, ty) == FieldDelivery::Sent {
                    sent.set(slot as usize);
                }
            }
        }
        for (entry_index, e) in object_layout.entries.iter().enumerate() {
            // A `Direct` scalar has no condition, type guard or duplicate slot, and always has
            // a cell: the primary part copies a raw one as it is. In a deferred part an
            // earlier part sent it.
            if !CHANGED && !DEFERRED && e.direct == Direct::Scalar {
                let cell = run.arena.cells[(first + e.cell_index as u32) as usize];
                if let Cell::Raw(span) = cell {
                    e.write_key(out);
                    put(out, run.arena.json(span));
                    continue;
                }
            }
            let status = if DEFERRED {
                self.field_delivery(e, ty)
            } else if e.holds(&run.buffers.cond_ok) && e.applies_to(&program.guards, ty) {
                // `cond_ok` holds where a condition's fields go out in the primary part
                FieldDelivery::Owned
            } else {
                FieldDelivery::Skip
            };
            if status == FieldDelivery::Skip {
                continue;
            }
            if let Some(slot) = e.duplicate_slot() {
                let slot = slot as usize;
                if DEFERRED && status == FieldDelivery::Owned && sent.has(slot) {
                    continue;
                }
                if !written.insert(slot) {
                    continue;
                }
            }
            let sent_field = DEFERRED && status == FieldDelivery::Sent;
            if sent_field {
                if self.sent_null::<CHANGED>(e, first, patch) {
                    self.leave(mark, found_mark, out);
                    return Written::SentNull;
                }
                // an earlier part wrote it: only an object can have more of this part under it
                if e.kind.children().is_none() {
                    continue;
                }
            }
            let entry_mark = self.mark(out);
            e.write_key(out);
            if e.kind == EntryKind::Typename {
                put_typename(run, ty, out);
                if DEFERRED {
                    self.owned += 1;
                }
                continue;
            }
            let mut cell = entry_cell(run, e, first);
            let mut below = None;
            // authorization or a plugin nulled it: it has an error, or needs none
            let mut forced = false;
            let mut changed = None;
            if CHANGED {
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
                if let Some(p) = patch.and_then(|p| p.key(e.response_key())) {
                    match &p.change {
                        Some(Change::Null) => forced = true,
                        // only scalars change, an earlier part's aren't written again
                        Some(Change::Json(json)) if !sent_field => {
                            out.extend_from_slice(json);
                            if DEFERRED {
                                self.owned += 1;
                            }
                            continue;
                        }
                        Some(Change::Json(_)) => {}
                        None => changed = Some(p),
                    }
                }
            }
            if forced {
                if !sent_field {
                    out.extend_from_slice(b"null");
                    // the cost shape keeps the object around it, like any null there
                    if e.non_null(0) && !self.cost_shape {
                        self.leave(mark, found_mark, out);
                        return Written::Null;
                    }
                    if DEFERRED {
                        self.owned += 1;
                    }
                    continue;
                }
                // an earlier part's field: walked as the null it went out as
                cell = Cell::Missing;
            }
            // most entries: a scalar the subgraph sent, copied as it is
            if let Cell::Raw(span) = cell {
                if e.kind.is_scalar() && e.list_depth == 0 {
                    put(out, run.arena.json(span));
                    if DEFERRED {
                        self.owned += 1;
                    }
                    continue;
                }
            }
            let field = place.down(Step::Field(e));
            let result = self
                .value::<CHANGED, DEFERRED>(&field, e, cell, 0, sent_field, below, changed, out);
            if DEFERRED && result == Written::SentNull && !e.non_null(0) {
                // the earlier part's null stopped at this field: nothing of this part under it
                self.rollback(entry_mark, out);
                continue;
            }
            if result != Written::Clean {
                self.up(
                    place.depth,
                    ty,
                    object_layout.field_name(entry_index, e),
                    first,
                );
                if matches!(result, Written::Null | Written::SentNull) {
                    self.leave(mark, found_mark, out);
                    return result;
                }
                dirty = true;
            }
            if DEFERRED {
                match status {
                    FieldDelivery::Owned => self.owned += 1,
                    // nothing of this part under it
                    _ if self.owned == entry_mark.owned => out.truncate(entry_mark.out),
                    _ => {}
                }
            }
        }
        // the first key's comma is the object's `{`
        if out.len() == mark {
            out.push(b'{');
        } else {
            out[mark] = b'{';
        }
        out.push(b'}');
        if self.announcing {
            self.objects.pop();
        }
        if dirty {
            Written::Dirty
        } else {
            Written::Clean
        }
    }

    /// Drops the object being written, from `mark` in the output and `found_mark` in the
    /// announced parts: a null goes up through it
    fn leave(&mut self, mark: usize, found_mark: usize, out: &mut Vec<u8>) {
        out.truncate(mark);
        self.found.truncate(found_mark);
        if self.announcing {
            self.objects.pop();
        }
    }

    /// Whether an earlier part's non-null field `e` of the object at `first` came back null:
    /// that part wrote null above it, not the object. A plugin's change decides over the cell
    fn sent_null<const CHANGED: bool>(
        &self,
        e: &FieldLayout,
        first: u32,
        patch: Option<&Patch>,
    ) -> bool {
        if e.kind == EntryKind::Typename || !e.non_null(0) {
            return false;
        }
        if let Some(p) = patch
            .filter(|_| CHANGED)
            .and_then(|p| p.key(e.response_key()))
        {
            match &p.change {
                Some(Change::Null) => return true,
                Some(Change::Json(_)) => return false,
                None => {}
            }
        }
        // Invalid enum values are handled separately from absent or null fields.
        matches!(entry_cell(self.run, e, first), Cell::Missing | Cell::Null)
    }

    /// Writes `cell` at list level `level` of entry `e`. `sent`: an earlier part wrote this
    /// value, a null under it can't stop here. `at`: where it is in the rejected paths
    // the writer's state as arguments: one call per value, a struct would cost more
    #[allow(clippy::too_many_arguments)]
    fn value<const CHANGED: bool, const DEFERRED: bool>(
        &mut self,
        place: &Place<'_, 'p>,
        e: &'p FieldLayout,
        cell: Cell,
        level: u8,
        sent: bool,
        at: Option<PathIndex>,
        patch: Option<&Patch>,
        out: &mut Vec<u8>,
    ) -> Written {
        // only a deferred part walks what an earlier part sent
        let sent = DEFERRED && sent;
        let non_null = !sent && e.non_null(level) && !self.cost_shape;
        // a null written here, `below` when it came up from under it: a nullable place still
        // has errors under it then
        let null = |out: &mut Vec<u8>, below: bool| {
            out.extend_from_slice(b"null");
            match (non_null, below) {
                (true, _) => Written::Null,
                (false, true) => Written::Dirty,
                (false, false) => Written::Clean,
            }
        };
        // a null that starts here, not one coming up from below. Only a non-null one gets
        // recorded
        let start = |w: &mut Self, out: &mut Vec<u8>| {
            w.origin(place, non_null, false);
            null(out, false)
        };
        match (cell, e.kind) {
            // an earlier part's null at a non-null item: it went up from there, to where that
            // part wrote null
            (Cell::Missing | Cell::Null, _) if sent && e.non_null(level) => Written::SentNull,
            (Cell::Missing | Cell::Null, _) => start(self, out),
            (Cell::List { start: first, len }, _) if level < e.list_depth => {
                let mark = out.len();
                // the parts the items before a null announced go with it
                let found_mark = self.found.len();
                let mut dirty = false;
                out.push(b'[');
                for i in 0..len {
                    if i > 0 {
                        out.push(b',');
                    }
                    let item = self.run.arena.items[(first + i) as usize];
                    let mut changed = None;
                    if let Some(p) = patch.filter(|_| CHANGED).and_then(|p| p.index(i)) {
                        match &p.change {
                            // a plugin nulled it: no error of ours. An earlier part's null
                            // went up from there.
                            Some(Change::Null) if sent && e.non_null(level + 1) => {
                                return Written::SentNull
                            }
                            Some(Change::Null) if e.non_null(level + 1) && !self.cost_shape => {
                                out.truncate(mark);
                                self.found.truncate(found_mark);
                                return null(out, true);
                            }
                            Some(Change::Null) => {
                                out.extend_from_slice(b"null");
                                continue;
                            }
                            Some(Change::Json(json)) if !sent => {
                                out.extend_from_slice(json);
                                continue;
                            }
                            Some(Change::Json(_)) => {}
                            None => changed = Some(p),
                        }
                    }
                    // only a deferred part goes back to it
                    let item_mark = DEFERRED.then(|| self.mark(out));
                    let at_item = place.down(Step::Item(i));
                    let result = self.value::<CHANGED, DEFERRED>(
                        &at_item,
                        e,
                        item,
                        level + 1,
                        sent,
                        at,
                        changed,
                        out,
                    );
                    match result {
                        Written::Clean => {}
                        Written::Dirty => dirty = true,
                        // the earlier part's null stopped at this item: it went out as null
                        Written::SentNull if DEFERRED && !e.non_null(level + 1) => {
                            if let Some(item_mark) = item_mark {
                                self.rollback(item_mark, out);
                            }
                            out.extend_from_slice(b"null");
                        }
                        Written::Null | Written::SentNull if sent => return result,
                        Written::Null | Written::SentNull => {
                            out.truncate(mark);
                            self.found.truncate(found_mark);
                            return null(out, true);
                        }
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
                match self.object::<CHANGED, DEFERRED>(place, layout, ty, first, at, patch, out) {
                    Written::Null if !sent => {
                        out.truncate(mark);
                        null(out, true)
                    }
                    written => written,
                }
            }
            _ => match write_leaf(self.run, e, cell, out) {
                Leaf::Written => Written::Clean,
                Leaf::BadEnum => {
                    self.origin(place, non_null, true);
                    null(out, true)
                }
                Leaf::Mismatch => start(self, out),
            },
        }
    }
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
