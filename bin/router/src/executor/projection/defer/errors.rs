//! Where an error goes: the part whose fields it's about, with its path cut to the selection.

use super::*;
use crate::executor::projection::response::FailedPlaces;
use rustc_hash::FxHashMap;

/// An error above or below a null explains it. Keep the shared paths and
/// failed requests for the whole payload, including newly announced children.
#[derive(Default)]
pub(super) struct Explanations {
    paths: ErrorPaths,
    pending: usize,
    failed: Option<FailedPlaces>,
}

#[derive(Default)]
struct ErrorPaths {
    here: bool,
    children: FxHashMap<Seg, ErrorPaths>,
}

impl ErrorPaths {
    fn add(&mut self, error: &GraphQLError) {
        let Some(path) = error_path(error) else {
            return;
        };
        let mut node = self;
        for key in path {
            node = node.children.entry(key.clone()).or_default();
        }
        node.here = true;
    }

    fn overlaps(&self, path: &[Seg]) -> bool {
        let mut node = self;
        for key in path {
            if node.here {
                return true;
            }
            let Some(child) = node.children.get(key) else {
                return false;
            };
            node = child;
        }
        node.here || !node.children.is_empty()
    }
}

/// Only objects along the error path can own it. Keep the first item of
/// each block too, for fetch errors without a path.
#[derive(Default)]
pub(super) struct PartIndex {
    paths: FxHashMap<Vec<Seg>, smallvec::SmallVec<[usize; 1]>>,
    first: FxHashMap<u16, usize>,
    len: usize,
}

impl PartIndex {
    pub(super) fn add(&mut self, p: &Pending) {
        self.paths
            .entry(p.at.path.clone())
            .or_default()
            .push(self.len);
        self.first.entry(p.at.block).or_insert(self.len);
        self.len += 1;
    }

    pub(super) fn candidates<'a>(
        &'a self,
        error: &'a GraphQLError,
    ) -> impl Iterator<Item = usize> + 'a {
        error_path(error).into_iter().flat_map(move |path| {
            (0..=path.len())
                .filter_map(move |n| self.paths.get(&path[..n]))
                .flatten()
                .copied()
        })
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static MATCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

enum Target {
    Object(usize),
    Block(Part),
}

/// An error's path cut back to what the operation selects, none when not even its first key
/// is (a response without `@defer`: everything's in one part)
pub(crate) fn cut_to_selection(run: &OperationRun, error: &mut GraphQLError) {
    let Some(path) = error_path(error) else {
        return;
    };
    let matched = Incremental::matched_len(run, run.program.root_layout, Part::Primary, path);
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
    /// How much of `path` part `part`'s selection has, from the object of `layout`: its keys,
    /// list indexes on the way counted
    pub(super) fn matched_len(run: &OperationRun, layout: u32, part: Part, path: &[Seg]) -> usize {
        let w = PartWriter::new(run, None, part, None);
        Self::match_from(&w, Some(layout), part, path, 0)
    }

    /// `matched_len` from segment `n` on. A key can be in a layout more than once, under
    /// different type conditions: the path doesn't say which, so each one gets a try
    fn match_from(
        w: &PartWriter,
        mut layout: Option<u32>,
        part: Part,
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
            e.response_key() == key
                && match w.delivery_part(e.cond) {
                    Some(delivered) if delivered == part => true,
                    Some(delivered) => w.is_ancestor_part(delivered) && e.kind.children().is_some(),
                    None => false,
                }
        });
        for e in entries {
            let child = e
                .kind
                .children()
                .map(|c| &program.children[c as usize])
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
        #[cfg(test)]
        MATCHES.set(MATCHES.get() + 1);
        let rest = path.strip_prefix(p.path.as_slice())?;
        Some(p.path.len() + Self::matched_len(run, p.layout, Part::Deferred(p.block), rest))
    }

    /// Build this only when we have errors. New children append to the index.
    pub(super) fn index_pending(&mut self) {
        for p in &self.pending[self.index.len..] {
            self.index.add(p);
        }
    }

    pub(super) fn has_block(&self, block: u16) -> bool {
        self.index.first.contains_key(&block)
    }

    /// The pending part from `from` on with more of `error`'s path than `floor`
    pub(super) fn owner(
        &mut self,
        run: &OperationRun,
        error: &GraphQLError,
        from: usize,
        floor: usize,
    ) -> Option<(usize, usize)> {
        if from == self.pending.len() {
            return None;
        }
        self.index_pending();
        self.index
            .candidates(error)
            .filter(|&i| i >= from)
            .filter_map(|i| Some((i, Self::matched(run, &self.pending[i].at, error)?)))
            .filter(|&(_, m)| m > floor)
            .max_by_key(|&(i, m)| (m, std::cmp::Reverse(i)))
    }

    /// The errors for the nulls a part found: each invalid enum value, and the nulls no error
    /// explains (`own`, the errors still waiting for any part, or a failed request)
    /// `above`: the objects the part's own object is in, an earlier part wrote them
    pub(super) fn null_errors(
        &self,
        run: &OperationRun,
        found: Vec<Found>,
        own: &[GraphQLError],
        above: &[u32],
        shared: &mut Explanations,
    ) -> Vec<GraphQLError> {
        if found.iter().all(|f| f.field.is_none()) {
            return found.iter().map(|f| f.error(run)).collect();
        }
        let failed = shared.failed.get_or_insert_with(|| {
            let waiting = self.waiting.iter().map(|(_, _, error)| error);
            for error in waiting.chain(self.unplaced.iter().map(|(_, error)| error)) {
                shared.paths.add(error);
            }
            failed_places(run)
        });
        for p in &self.pending[shared.pending..] {
            for error in &p.errors {
                shared.paths.add(error);
            }
        }
        shared.pending = self.pending.len();
        let mut local = ErrorPaths::default();
        for error in own {
            local.add(error);
        }
        found
            .iter()
            .filter(|f| {
                let objects = f.objects.iter().chain(above).copied();
                f.field.is_none()
                    || (!local.overlaps(&f.path)
                        && !shared.paths.overlaps(&f.path)
                        && !explained::<&[Seg]>(&f.path, objects, &[], failed))
            })
            .map(|f| f.error(run))
            .collect()
    }

    // The path picks the object. The fetch's block breaks ties and catches
    // errors with no path. A nested block may still be waiting for its parent.
    fn target(&mut self, run: &OperationRun, part: Part, error: &GraphQLError) -> Option<Target> {
        let path = error_path(error).unwrap_or_default();
        let primary = Self::matched_len(run, run.program.root_layout, Part::Primary, path);
        let Part::Deferred(block) = part else {
            return self
                .owner(run, error, 0, primary)
                .map(|(i, _)| Target::Object(i));
        };
        self.index_pending();
        let fallback = self.index.first.get(&block).copied();
        let mut best = None;
        for i in self.index.candidates(error) {
            let p = &self.pending[i];
            let same = p.at.block == block;
            let Some(m) = Self::matched(run, &p.at, error) else {
                continue;
            };
            if !same && m <= primary {
                continue;
            }
            let score = (m, same, std::cmp::Reverse(i));
            if best.is_none_or(|(old, _)| score > old) {
                best = Some((score, i));
            }
        }
        if !self.primary_sent && primary == path.len() && primary > best.map_or(0, |((m, ..), _)| m)
        {
            return None;
        }
        if let Some(((m, ..), i)) = best {
            if fallback.is_some() || m == path.len() {
                return Some(Target::Object(i));
            }
        }
        if let Some(i) = fallback {
            return Some(Target::Object(i));
        }
        let mut parent = run.program.blocks[block as usize].parent;
        while let Part::Deferred(b) = parent {
            if self.has_block(b) {
                return Some(Target::Block(part));
            }
            parent = run.program.blocks[b as usize].parent;
        }
        None
    }

    pub(super) fn place_children(&mut self, run: &OperationRun, leftovers: &mut Vec<GraphQLError>) {
        for (part, error) in std::mem::take(&mut self.unplaced) {
            self.place(run, part, error, leftovers);
        }
    }

    pub(super) fn place(
        &mut self,
        run: &OperationRun,
        part: Part,
        error: GraphQLError,
        own: &mut Vec<GraphQLError>,
    ) {
        match self.target(run, part, &error) {
            Some(Target::Object(i)) => self.pending[i].errors.push(error),
            Some(Target::Block(b)) => self.unplaced.push((b, error)),
            None => own.push(error),
        }
    }

    /// Keep the hook status for each batch, but place each error by the path
    /// the hook gives back. Only primary execution errors set the HTTP head.
    pub(super) fn route(
        &mut self,
        run: &OperationRun,
        errors: Vec<GraphQLError>,
        // `errors`' own, in the same order
        origins: Vec<Option<Origin>>,
        generated: Vec<GraphQLError>,
        mut hooks: Option<&mut Hooks<'_, '_>>,
    ) -> Vec<GraphQLError> {
        let mut own = Vec::new();
        if errors.is_empty() && self.waiting.is_empty() && generated.is_empty() {
            return own;
        }
        let incoming = (errors.into_iter().zip(origins))
            .map(|(e, from)| (Part::Primary, from, e))
            .chain(
                (std::mem::take(&mut self.waiting).into_iter())
                    .map(|(part, request, e)| (part, Some(origin(request, &e)), e)),
            );
        let generated = generated.into_iter().map(|e| (Part::Primary, None, e));
        let Some(hooks) = hooks.as_mut() else {
            for (part, from, error) in incoming.chain(generated) {
                self.remember(from, &error);
                self.place(run, part, error, &mut own);
            }
            return own;
        };
        // Split before calling plugins. A path edit affects placement only.
        let (held, primary): (Vec<_>, Vec<_>) = incoming
            .partition(|(part, _, e)| self.primary_sent || self.target(run, *part, e).is_some());
        for (batch, head) in [(held, false), (primary, true), (generated.collect(), false)] {
            let mut status = StatusCode::OK;
            for (part, from, mut error) in batch {
                (error, status) = (hooks.error)(error, status);
                self.remember(from, &error);
                self.place(run, part, error, &mut own);
            }
            if head && !self.primary_sent {
                self.status = status;
            }
        }
        own
    }
}
