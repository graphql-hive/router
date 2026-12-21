//! Entity reuse: an entity the response already has is copied, not fetched again
//! (`traffic_shaping.entity_reuse`).

use crate::executor::execution::plan::OperationRun;
use crate::executor::projection::request::{named_seed, rep_by_name};
use crate::executor::response::storage::Cell;
use crate::fast_exec::program::{Alias, Reuse};

/// An object of the response an entity target can be copied from
#[derive(Clone, Copy)]
pub(crate) struct SourceObject {
    /// Which of `Reuse::sources` it was found at
    source: u32,
    /// Its first cell
    first: u32,
}

impl OperationRun<'_, '_> {
    /// Indexes the objects at the alias's reuse sources by the fingerprint its targets get. An
    /// object missing a copied field (a condition was off) isn't a source.
    pub(crate) fn index_sources(&mut self, alias: &Alias, reuse: &Reuse) {
        self.buffers.sources.clear();
        let mut found = std::mem::take(&mut self.buffers.reuse_found);
        for (index, source) in reuse.sources.iter().enumerate() {
            found.clear();
            self.walk(&source.path, &mut found);
            for &cell in &found {
                let Cell::Object { first, .. } = cell else {
                    continue;
                };
                let cells = &self.arena.cells;
                if source
                    .copy
                    .iter()
                    .any(|&c| cells[(first + c as u32) as usize] == Cell::Missing)
                {
                    continue;
                }
                // the same start `collect` gives a target with this name
                let Some((r, k)) = self
                    .typename(first, source.typename)
                    .and_then(|name| rep_by_name(&alias.reps, name))
                else {
                    continue;
                };
                let Some(h) = self.fingerprint(&source.reps[r], first, named_seed(r, k)) else {
                    continue;
                };
                let object = SourceObject {
                    source: index as u32,
                    first,
                };
                self.buffers.sources.entry(h).or_insert(object);
            }
        }
        self.buffers.reuse_found = found;
    }

    /// Fills the alias's cells of the target at `first` from `from`
    #[inline]
    pub(crate) fn copy_from_source(&mut self, reuse: &Reuse, first: u32, from: SourceObject) {
        let source = &reuse.sources[from.source as usize];
        let cells = &mut self.arena.cells;
        for (&to, &at) in reuse.copy.iter().zip(source.copy.iter()) {
            cells[(first + to as u32) as usize] = cells[(from.first + at as u32) as usize];
        }
    }
}
