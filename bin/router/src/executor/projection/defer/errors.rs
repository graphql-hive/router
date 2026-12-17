//! Where an error goes: the part whose fields it's about, with its path cut to the selection.

use super::*;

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

pub(super) fn error_path(error: &GraphQLError) -> Option<&[Seg]> {
    error.path.as_ref().map(|p| p.segments.as_slice())
}

/// Cuts an error's path back to its first `matched` segments, none takes it out
pub(super) fn truncate_path(error: &mut GraphQLError, matched: usize) {
    if matched == 0 {
        error.path = None;
    } else if let Some(path) = error.path.as_mut() {
        path.segments.truncate(matched);
    }
}

impl<'a> Incremental<'a> {
    /// The errors waiting for a fragment that can't go out anymore: neither it nor a fragment
    /// it's in has a pending part (its object went null, or wasn't there). They go with the
    /// payload that's being written
    pub(super) fn orphans(&mut self, run: &OperationRun) -> Vec<GraphQLError> {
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

    /// How much of `path` part `part`'s selection has, from the object of `layout`: its keys,
    /// list indexes on the way counted
    pub(super) fn matched_len(run: &OperationRun, layout: u32, part: u32, path: &[Seg]) -> usize {
        let w = PartWriter::new(run, None, part, None, Vec::new());
        Self::match_from(&w, Some(layout), part, path, 0)
    }

    /// `matched_len` from segment `n` on. A key can be in a layout more than once, under
    /// different type conditions: the path doesn't say which, so each one gets a try
    fn match_from(
        w: &PartWriter,
        mut layout: Option<u32>,
        part: u32,
        path: &[Seg],
        mut n: usize,
    ) -> usize {
        let program = w.run.program;
        // list indexes don't change the layout
        while let Some(Seg::Index(_)) = path.get(n) {
            n += 1;
        }
        let Some(Seg::String(key)) = path.get(n) else {
            return n;
        };
        let Some(l) = layout.take() else {
            return n;
        };
        let mut best = n;
        let entries = program.layouts[l as usize].entries.iter().filter(|e| {
            entry_key(e) == key
                && match w.delivery_part(e.cond) {
                    Some(o) if o == part => true,
                    Some(o) => w.is_ancestor_part(o) && e.kind == EntryKind::Object,
                    None => false,
                }
        });
        for e in entries {
            let child = (e.kind == EntryKind::Object)
                .then(|| &program.children[e.child as usize])
                .filter(|c| c.ty != NONE)
                .map(|c| c.layout);
            best = best.max(Self::match_from(w, child, part, path, n + 1));
            if best == path.len() {
                break;
            }
        }
        best
    }

    /// How much of `error`'s path pending part `p` has, `None` when the path doesn't go
    /// through its object
    pub(super) fn matched(
        run: &OperationRun,
        p: &DeferInstance,
        error: &GraphQLError,
    ) -> Option<usize> {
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
    pub(super) fn owner(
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

    /// The errors for the nulls a part found: each invalid enum value, and the nulls no error
    /// explains (`own`, the errors still waiting for any part, or a failed request)
    /// `above`: the objects the part's own object is in, an earlier part wrote them
    pub(super) fn null_errors(
        &self,
        run: &OperationRun,
        found: Vec<Found>,
        own: &[&[GraphQLError]],
        above: &[u32],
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
                let objects = f.objects.iter().chain(above).copied();
                f.field.is_none() || !explained(&f.path, objects, &paths, &failed)
            })
            .map(|f| f.error(run))
            .collect()
    }

    /// Gives errors on fields a pending part delivers to that part, gives back the others with
    /// their paths cut to what this part has
    pub(super) fn route(
        &mut self,
        run: &OperationRun,
        errors: Vec<GraphQLError>,
    ) -> Vec<GraphQLError> {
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
    pub(super) fn later_part_has(run: &OperationRun, error: &GraphQLError) -> bool {
        let Some(path) = error_path(error) else {
            return false;
        };
        let root = run.program.root_layout;
        let floor = Self::matched_len(run, root, NONE, path);
        (0..run.buffers.effective_blocks.len() as u32)
            .filter(|&b| run.buffers.effective_blocks[b as usize] == b)
            .any(|b| Self::matched_len(run, root, b, path) > floor)
    }
}
