//! Writing a part: the fields that go out in it, the ones it announces for later, and its errors.

use super::*;
use std::num::NonZeroU32;

/// The primary part's `data`
/// `patches`: what plugins changed in it
pub(crate) fn primary<'p>(
    run: &OperationRun<'p, '_>,
    rejected: Option<&Trie>,
    patches: Option<&Patch>,
    out: &mut Vec<u8>,
) -> PartWriteResult<'p> {
    let mut w = PartWriter::new(run, rejected, Part::Primary, None);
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
            if matches!(written, Written::Null | Written::SentNull) {
                out.extend_from_slice(b"null");
            }
        }
        _ => out.extend_from_slice(b"null"),
    }
    w.done()
}

pub(super) fn patch_at<'a>(patches: &'a Patch, path: &[Seg]) -> Option<&'a Patch> {
    let mut node = patches;
    for item in path {
        node = match item {
            Seg::String(key) => node.key(key)?,
            Seg::Index(i) => node.index(*i as u32)?,
        };
    }
    Some(node)
}

/// A deferred part's `data`, its object's fields
/// `patches`: what plugins changed in the primary part, from the root.
/// `went_out`: the parts written with data before this one,
/// in an earlier payload or earlier in this one: (block, its object)
pub(crate) fn part<'p>(
    run: &OperationRun<'p, '_>,
    rejected: Option<&Trie>,
    patches: Option<&Patch>,
    went_out: &rustc_hash::FxHashSet<(u16, u32)>,
    at: &DeferInstance,
    out: &mut Vec<u8>,
) -> Result<PartWriteResult<'p>, Failed<'p>> {
    let mut w = PartWriter::new(run, rejected, Part::Deferred(at.block), Some(went_out));
    w.path.extend(at.path.iter().map(|s| match s {
        Seg::String(k) => PathSeg::Key(k),
        Seg::Index(i) => PathSeg::Index(*i),
    }));
    // the objects above the part's own, its own goes on when it's written
    w.objects
        .extend_from_slice(&at.objects[..at.objects.len().saturating_sub(1)]);
    let patch = patches.and_then(|p| patch_at(p, &at.path));
    let mark = out.len();
    let written = if rejected.is_some() || patch.is_some() {
        w.object::<true>(at.layout, at.ty, at.first, at.rejected_at, patch, 0, out)
    } else {
        w.object::<false>(at.layout, at.ty, at.first, None, None, 0, out)
    };
    if matches!(written, Written::Null | Written::SentNull) {
        out.truncate(mark);
        return Err(Failed(w.done().nulls));
    }
    Ok(w.done())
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
            path: Default::default(),
            found: Vec::new(),
            owned: 0,
            nulls: Vec::new(),
            objects: Vec::new(),
        }
    }

    pub(super) fn done(self) -> PartWriteResult<'p> {
        PartWriteResult {
            announced_parts: self.found,
            nulls: self.nulls.into_iter().map(|n| n.found).collect(),
        }
    }

    /// A null starts here, `bad_enum` when it's an enum value the schema doesn't have.
    /// `forced`: a plugin or authorization put the null there, so it isn't this writer's to
    /// explain.
    pub(super) fn origin(&mut self, non_null: bool, bad_enum: bool, forced: bool) {
        if (non_null && !forced) || bad_enum {
            self.record(bad_enum);
        }
    }

    /// Where the output lists stand now, to go back to with `rollback`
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

    fn owned_path(&self) -> Vec<Seg> {
        self.path
            .iter()
            .map(|&s| match s {
                PathSeg::Key(k) => Seg::String(k.into()),
                PathSeg::Index(i) => Seg::Index(i),
            })
            .collect()
    }

    #[cold]
    pub(super) fn record(&mut self, bad_enum: bool) {
        // the field and the objects it's in come on the way back up
        self.nulls.push(OpenNull {
            found: Found {
                path: self.owned_path(),
                field: None,
                objects: Vec::new(),
            },
            depth: u16::MAX,
            settled: bad_enum,
        });
    }

    /// A null under field `name` of the object at `depth` (its first cell `first`) came back up:
    /// the ones still open get the object, and the field when it's the one they started in
    #[cold]
    pub(super) fn up(&mut self, depth: u16, ty: TypeId, name: &'p str, first: u32) {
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

    pub(super) fn field_delivery(&self, e: &FieldLayout, ty: TypeId) -> FieldDelivery {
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
    pub(super) fn announce(
        &mut self,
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
                    path: self.owned_path(),
                    layout,
                    ty,
                    first,
                    rejected_at: at,
                    objects: self.objects.clone(),
                });
            }
        }
    }

    /// `at`: where the object is in the rejected paths, `None` when nothing under it is
    /// `CHANGED`: rejected fields or plugin changes to follow, the usual write has neither and
    /// skips their checks
    // the writer's state as arguments: one call per value, a struct would cost more
    #[allow(clippy::too_many_arguments)]
    pub(super) fn object<const CHANGED: bool>(
        &mut self,
        layout: u32,
        ty: TypeId,
        first: u32,
        at: Option<PathIndex>,
        // what plugins changed under this object
        patch: Option<&Patch>,
        depth: u16,
        out: &mut Vec<u8>,
    ) -> Written {
        let program: &'p crate::fast_exec::program::ExecutionProgram = self.run.program;
        let object_layout: &'p ObjectLayout = &program.layouts[layout as usize];
        let mark = out.len();
        let found_mark = self.found.len();
        self.objects.push(first);
        if !object_layout.anchors.is_empty() {
            self.announce(object_layout, layout, ty, first, at);
        }
        // a fragment segment names the object's own type, same as the plain writer
        let typed = match (self.rejected, at) {
            (Some(trie), Some(at)) if CHANGED => trie
                .find_segment_at_position(at, PathSegment::Fragment(self.run.schema.type_name(ty)))
                .map(|(i, _)| i),
            _ => None,
        };
        // keys an earlier part wrote at some place, and keys written here
        let mut sent = WrittenKeys::new(object_layout.duplicate_slot_count);
        let mut written = WrittenKeys::new(object_layout.duplicate_slot_count);
        let mut dirty = false;
        if self.part != Part::Primary && object_layout.duplicate_slot_count > 0 {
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
            let status = self.field_delivery(e, ty);
            if status == FieldDelivery::Skip {
                continue;
            }
            if let Some(slot) = e.duplicate_slot() {
                let slot = slot as usize;
                if status == FieldDelivery::Owned && sent.has(slot) || written.has(slot) {
                    continue;
                }
                written.set(slot);
            }
            if status == FieldDelivery::Sent && self.sent_null::<CHANGED>(e, first, patch) {
                out.truncate(mark);
                self.found.truncate(found_mark);
                self.objects.pop();
                return Written::SentNull;
            }
            // an earlier part wrote it: only an object can have more of this part under it
            if status == FieldDelivery::Sent && e.kind.children().is_none() {
                continue;
            }
            let entry_mark = self.mark(out);
            e.write_key(out);
            if e.kind == EntryKind::Typename {
                put_typename(self.run, ty, out);
                self.owned += 1;
                continue;
            }
            let mut cell = entry_cell(self.run, e, first);
            let mut below = None;
            let mut forced = false;
            if let (true, Some(trie), Some(at)) = (CHANGED, self.rejected, at) {
                for pos in [Some(at), typed].into_iter().flatten() {
                    match trie.find_segment_at_position(pos, PathSegment::Field(e.response_key())) {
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
            if let Some(p) = patch
                .filter(|_| CHANGED)
                .and_then(|p| p.key(e.response_key()))
            {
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
            self.path.push(PathSeg::Key(e.response_key()));
            let result = self.value::<CHANGED>(
                e,
                cell,
                0,
                status == FieldDelivery::Sent,
                forced,
                below,
                changed,
                depth + 1,
                out,
            );
            self.path.truncate(path_mark);
            if result == Written::SentNull && !e.non_null(0) {
                // the earlier part's null stopped at this field: nothing of this part under it
                self.rollback(entry_mark, out);
                continue;
            }
            if result != Written::Clean {
                self.up(depth, ty, object_layout.field_name(entry_index, e), first);
                if matches!(result, Written::Null | Written::SentNull) {
                    out.truncate(mark);
                    self.found.truncate(found_mark);
                    self.objects.pop();
                    return result;
                }
                dirty = true;
            }
            match status {
                FieldDelivery::Owned => self.owned += 1,
                // nothing of this part under it
                _ if self.owned == entry_mark.owned => out.truncate(entry_mark.out),
                _ => {}
            }
        }
        if out.len() == mark {
            out.push(b'{');
        } else {
            out[mark] = b'{';
        }
        out.push(b'}');
        self.objects.pop();
        if dirty {
            Written::Dirty
        } else {
            Written::Clean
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

    /// `sent`: an earlier part wrote this value, a null under it can't stop here. `forced`: a
    /// plugin or authorization made this value null. `at`: where it is in the rejected paths
    // the writer's state as arguments: one call per value, a struct would cost more
    #[allow(clippy::too_many_arguments)]
    pub(super) fn value<const CHANGED: bool>(
        &mut self,
        e: &FieldLayout,
        cell: Cell,
        level: u8,
        sent: bool,
        forced: bool,
        at: Option<PathIndex>,
        patch: Option<&Patch>,
        depth: u16,
        out: &mut Vec<u8>,
    ) -> Written {
        let non_null = !sent && e.non_null(level);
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
            w.origin(non_null, false, forced);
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
                    let mut item = self.run.arena.items[(first + i) as usize];
                    let mut item_forced = false;
                    let mut changed = None;
                    if let Some(p) = patch.filter(|_| CHANGED).and_then(|p| p.index(i)) {
                        match &p.change {
                            Some(Change::Null) => {
                                item = Cell::Missing;
                                item_forced = true;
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
                    self.path.push(PathSeg::Index(i as usize));
                    let item_mark = self.mark(out);
                    let result = self.value::<CHANGED>(
                        e,
                        item,
                        level + 1,
                        sent,
                        item_forced,
                        at,
                        changed,
                        depth,
                        out,
                    );
                    self.path.truncate(path_mark);
                    match result {
                        Written::Clean => {}
                        Written::Dirty => dirty = true,
                        // the earlier part's null stopped at this item: it went out as null
                        Written::SentNull if !e.non_null(level + 1) => {
                            self.rollback(item_mark, out);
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
                match self.object::<CHANGED>(layout, ty, first, at, patch, depth, out) {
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
                    self.origin(non_null, true, forced);
                    null(out, true)
                }
                Leaf::Mismatch => start(self, out),
            },
        }
    }
}
