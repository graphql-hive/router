//! Entity reuse: an entity the response already has is copied, not fetched again
//! (`traffic_shaping.entity_reuse`).

use crate::executor::execution::plan::OperationRun;
use crate::executor::projection::request::{named_seed, rep_by_name};
use crate::executor::response::storage::Cell;
use crate::fast_exec::program::{Alias, Reuse};

impl OperationRun<'_, '_> {
    /// Indexes the objects at the alias's reuse sources by the fingerprint its targets get. An
    /// object missing a copied field (a condition was off) isn't a source.
    pub(crate) fn index_sources(&mut self, alias: &Alias, reuse: &Reuse) {
        self.buffers.sources.clear();
        let mut found = std::mem::take(&mut self.buffers.reuse_found);
        for (si, source) in reuse.sources.iter().enumerate() {
            found.clear();
            self.walk(&source.path, &mut found);
            for &cell in &found {
                let Cell::Object { first, .. } = cell else {
                    continue;
                };
                let complete = source
                    .copy
                    .iter()
                    .all(|&c| self.arena.cells[(first + c as u32) as usize] != Cell::Missing);
                if !complete {
                    continue;
                }
                // the same start `collect` gives a target with this name
                let Some((r, k)) = self
                    .typename(first, source.typename)
                    .and_then(|n| rep_by_name(&alias.reps, n))
                else {
                    continue;
                };
                let Some(h) = self.fingerprint(&source.reps[r], first, named_seed(r, k)) else {
                    continue;
                };
                self.buffers
                    .sources
                    .entry(h)
                    .or_insert(((si as u64) << 32) | first as u64);
            }
        }
        self.buffers.reuse_found = found;
    }
}
