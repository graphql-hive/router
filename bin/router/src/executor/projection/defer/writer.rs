//! Writing a part: the fields that go out in it, the ones it announces for later, and its errors.

use super::*;

/// The primary part's `data`
/// `patches`: what plugins changed in it
pub(crate) fn primary<'p>(
    run: &OperationRun<'p, '_>,
    rejected: Option<&Trie>,
    patches: Option<&Patch>,
    out: &mut Vec<u8>,
) -> PartWriteResult<'p> {
    let mut w = PartWriter::new(run, rejected, NONE, None, Vec::new());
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
pub(super) fn patch_at<'a>(patches: &'a Patch, path: &[u8]) -> Option<&'a Patch> {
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
/// writer's path, kept between parts. `went_out`: the parts written with data before this one,
/// in an earlier payload or earlier in this one: (block, its object)
pub(crate) fn part<'p>(
    run: &OperationRun<'p, '_>,
    rejected: Option<&Trie>,
    patches: Option<&Patch>,
    went_out: &rustc_hash::FxHashSet<(u32, u32)>,
    at: &DeferInstance,
    path: &mut Vec<u8>,
    out: &mut Vec<u8>,
) -> Result<PartWriteResult<'p>, Failed<'p>> {
    let mut buf = std::mem::take(path);
    buf.clear();
    buf.extend_from_slice(&at.path);
    let mut w = PartWriter::new(run, rejected, at.block, Some(went_out), buf);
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
    *path = std::mem::take(&mut w.path);
    if written == W::Null {
        out.truncate(mark);
        return Err(Failed(w.nulls));
    }
    Ok(w.done())
}

impl<'r, 'p, 's> PartWriter<'r, 'p, 's> {
    pub(super) fn new(
        run: &'r OperationRun<'p, 's>,
        rejected: Option<&'r Trie<'r>>,
        ctx: u32,
        went_out: Option<&'r rustc_hash::FxHashSet<(u32, u32)>>,
        path: Vec<u8>,
    ) -> Self {
        PartWriter {
            run,
            rejected,
            ctx,
            went_out,
            path,
            found: Vec::new(),
            owned: 0,
            nulls: Vec::new(),
            open: Vec::new(),
            forced: false,
            gone: false,
            objects: Vec::new(),
        }
    }

    pub(super) fn done(self) -> PartWriteResult<'p> {
        PartWriteResult {
            announced_parts: self.found,
            nulls: self.nulls,
        }
    }

    /// A null starts here, `bad_enum` when it's an enum value the schema doesn't have
    pub(super) fn origin(&mut self, non_null: bool, bad_enum: bool) {
        let forced = std::mem::take(&mut self.forced);
        if (non_null && !forced) || bad_enum {
            self.record(bad_enum);
        }
    }

    #[cold]
    pub(super) fn record(&mut self, bad_enum: bool) {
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
    pub(super) fn up(&mut self, depth: u16, ty: TypeId, name: &'p str, first: u32) {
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

    /// Whether part `o` went out before this one: the primary part, a part this one is
    /// nested in, or another part written before it
    pub(super) fn is_ancestor_part(&self, candidate_part: u32) -> bool {
        if self.ctx == NONE {
            return false;
        }
        if candidate_part == NONE {
            return true;
        }
        // another part written before, at an object this one is in
        if let Some(out) = self.went_out.filter(|s| !s.is_empty()) {
            if (self.objects.iter()).any(|&f| out.contains(&(candidate_part, f))) {
                return true;
            }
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
    pub(super) fn delivery_part(&self, cond: u32) -> Option<u32> {
        if cond == 0 {
            return Some(NONE);
        }
        let s = &self.run.buffers;
        // without `@defer` there's one part, and only `cond_ok` is filled in (error paths
        // are cut to the selection through here on every response)
        if self.run.program.blocks.is_empty() {
            return s.cond_ok[cond as usize].then_some(NONE);
        }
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

    pub(super) fn field_delivery(&self, e: &FieldLayout, ty: TypeId) -> FieldDelivery {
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
    pub(super) fn announce(
        &mut self,
        l: &ObjectLayout,
        layout: u32,
        ty: TypeId,
        first: u32,
        at: Option<PathIndex>,
    ) {
        let program = self.run.program;
        let s = &self.run.buffers;
        // the object's own: an earlier one is at another place, or another object
        let start = self.found.len();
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
            let dup = self.found[start..].iter().any(|i| i.block == b);
            if parent == self.ctx && !dup {
                self.found.push(DeferInstance {
                    block: b,
                    path: self.path.clone(),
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
    ) -> W {
        let program: &'p crate::fast_exec::program::ExecutionProgram = self.run.program;
        let l: &'p ObjectLayout = &program.layouts[layout as usize];
        let mark = out.len();
        let found_mark = self.found.len();
        self.objects.push(first);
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
            // every place of a key walks the same child, so the sent copy is the one to walk:
            // a null under it then fails the part instead of overwriting what went out
            for e in l.entries.iter().filter(|e| e.duplicate_slot != NO_DUP) {
                if self.field_delivery(e, ty) == FieldDelivery::Sent {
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
            if status == FieldDelivery::Sent && self.sent_null::<CHANGED>(e, first, patch) {
                self.gone = true;
                out.truncate(mark);
                self.found.truncate(found_mark);
                self.objects.pop();
                return W::Null;
            }
            if status == FieldDelivery::Sent && e.kind != EntryKind::Object {
                continue;
            }
            let key_mark = out.len();
            let before = self.owned;
            let marks = (self.found.len(), self.nulls.len(), self.open.len());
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
            if result == W::Null && self.gone && e.non_null_mask & 1 == 0 {
                // the earlier part's null stopped at this field: nothing of this part under it
                self.gone = false;
                out.truncate(key_mark);
                self.found.truncate(marks.0);
                self.nulls.truncate(marks.1);
                self.open.truncate(marks.2);
                self.owned = before;
                continue;
            }
            if result != W::Clean {
                self.up(depth, ty, l.field_name(n, e), first);
                if result == W::Null {
                    out.truncate(mark);
                    self.found.truncate(found_mark);
                    self.objects.pop();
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
        self.objects.pop();
        if dirty {
            W::Dirty
        } else {
            W::Clean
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
        if e.kind == EntryKind::Typename || e.non_null_mask & 1 == 0 {
            return false;
        }
        if let Some(p) = patch.filter(|_| CHANGED).and_then(|p| p.key(entry_key(e))) {
            match &p.change {
                Some(Change::Null) => return true,
                Some(Change::Json(_)) => return false,
                None => {}
            }
        }
        // ponytail: only a missing or null value, not a bad enum
        e.cell_index == NO_FIELD
            || matches!(
                self.run.arena.cells[(first + e.cell_index as u32) as usize],
                Cell::Missing | Cell::Null
            )
    }

    /// `sent`: an earlier part wrote this value, a null under it can't stop here. `at`: where
    /// it is in the rejected paths
    // the writer's state as arguments: one call per value, a struct would cost more
    #[allow(clippy::too_many_arguments)]
    pub(super) fn value<const CHANGED: bool>(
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
            // an earlier part's null at a non-null item: it went up from there, to where that
            // part wrote null
            Cell::Missing | Cell::Null if sent && e.non_null_mask & (1 << level) != 0 => {
                self.gone = true;
                W::Null
            }
            Cell::Missing | Cell::Null => start(self, out),
            Cell::List { start: first, len } if level < e.list_depth => {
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
                    let item_mark = (out.len(), self.found.len(), self.nulls.len());
                    let (open_mark, owned) = (self.open.len(), self.owned);
                    let result =
                        self.value::<CHANGED>(e, item, level + 1, sent, at, changed, depth, out);
                    self.path.truncate(path_mark);
                    match result {
                        W::Clean => {}
                        W::Dirty => dirty = true,
                        // the earlier part's null stopped at this item: it went out as null
                        W::Null if self.gone && e.non_null_mask & (2 << level) == 0 => {
                            self.gone = false;
                            out.truncate(item_mark.0);
                            out.extend_from_slice(b"null");
                            self.found.truncate(item_mark.1);
                            self.nulls.truncate(item_mark.2);
                            self.open.truncate(open_mark);
                            self.owned = owned;
                        }
                        W::Null if sent => return W::Null,
                        W::Null => {
                            out.truncate(mark);
                            self.found.truncate(found_mark);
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
