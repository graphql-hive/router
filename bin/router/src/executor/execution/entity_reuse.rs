//! Entity reuse: an entity the response already has is copied, not fetched again
//! (`traffic_shaping.entity_reuse`).

use crate::executor::execution::plan::OperationRun;
use crate::executor::projection::request::mix_cell;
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
                let name = self.typename(first, source.typename);
                let r = match name {
                    Some(n) => alias
                        .reps
                        .iter()
                        .position(|r| r.names.iter().any(|t| &**t == n)),
                    None => None,
                };
                let Some(r) = r else {
                    continue;
                };
                let tn = self.arena.cells[(first + source.typename as u32) as usize];
                let Some(h) =
                    self.fingerprint(&source.reps[r], first, mix_cell(&self.arena, r as u64, tn))
                else {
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
