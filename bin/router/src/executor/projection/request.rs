//! Entity representations: what goes into an entity request's `representations`, read from
//! the store cell by cell, each distinct entity once.

use crate::executor::execution::plan::{write_cell_raw, OperationRun};
use crate::executor::response::storage::{Arena, Cell, Span};
use crate::fast_exec::program::{Alias, RepresentationField, RepresentationTemplate, NO_FIELD};

#[derive(Clone, Copy)]
enum Match {
    Source(u64),
    Sent(u32),
}

// Repeated parsed subtrees share immutable scalar spans. Match all inputs,
// including the type, before bypassing representation hashing and lookup.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Inputs([Span; 4]);

impl Inputs {
    fn read(arena: &Arena, first: u32, slots: &[u16; 4]) -> Option<Self> {
        let get = |i: u16| match arena.cells[(first + i as u32) as usize] {
            Cell::Raw(span) => Some(span),
            _ => None,
        };
        Some(Self([
            get(slots[0])?,
            get(slots[1])?,
            get(slots[2])?,
            get(slots[3])?,
        ]))
    }

    fn slot(self) -> usize {
        (self.0[1].start.wrapping_mul(0x9e3779b9) >> 28) as usize
    }
}

impl OperationRun<'_, '_> {
    /// Finds the entity targets of an alias and writes their representations into `body`,
    /// each distinct one once. Returns how many it wrote.
    /// `walked`: `found` already holds what this alias's paths lead to.
    pub(crate) fn collect(
        &mut self,
        alias: &Alias,
        walked: bool,
        body: &mut Vec<u8>,
        targets: &mut Vec<(u32, u32)>,
    ) -> u32 {
        self.buffers.seen.clear();
        let mut found = std::mem::take(&mut self.buffers.found);
        if !walked {
            found.clear();
            for path in alias.paths.iter() {
                self.walk(path, &mut found);
            }
        }
        let mut count = 0u32;
        let typename = self.program.classes[alias.class as usize].typename;
        // never once something failed: what's in the response may be missing or partial
        let reuse = alias.reuse.as_deref().filter(|_| !self.buffers.failed);
        if let Some(reuse) = reuse {
            self.index_sources(alias, reuse);
        }
        let mut recent = [None; 16];
        let slots = match &*alias.reps {
            [rep]
                if found.len() >= 16
                    && typename != NO_FIELD
                    && (1..=3).contains(&rep.fields.len())
                    && rep.fields.iter().all(|f| {
                        f.field != NO_FIELD
                            && f.fallbacks.is_empty()
                            && f.fields.is_empty()
                            && f.on.is_empty()
                            && !f.typename
                    }) =>
            {
                let mut slots = [typename; 4];
                for (to, f) in slots[1..].iter_mut().zip(&rep.fields) {
                    *to = f.field;
                }
                Some(slots)
            }
            _ => None,
        };
        for &cell in &found {
            let Cell::Object { first, .. } = cell else {
                continue;
            };
            let inputs = slots
                .as_ref()
                .and_then(|s| Inputs::read(&self.arena, first, s));
            if let Some(key) = inputs {
                if let Some((saved, action)) = recent[key.slot()] {
                    if key == saved {
                        match action {
                            Match::Source(at) => self.copy_source(reuse.unwrap(), first, at),
                            Match::Sent(idx) => targets.push((first, idx)),
                        }
                        continue;
                    }
                }
            }
            let name = self.typename(first, typename);
            let (r, named) = match name.map(|n| rep_by_name(&alias.reps, n)) {
                Some(Some((r, k))) => (r, Some(k)),
                None if alias.reps.len() == 1 => (0, None),
                _ => continue,
            };
            let rep = &alias.reps[r];
            if !self.conditions_met(&rep.when) {
                continue; // everything its type is asked here is switched off
            }
            // a duplicate is found by a hash of its cells, before writing anything
            let seed = match (named, typename) {
                (Some(k), _) => named_seed(r, k),
                (None, NO_FIELD) => mix_cell(&self.arena, r as u64, Cell::Missing),
                (None, t) => mix_cell(
                    &self.arena,
                    r as u64,
                    self.arena.cells[(first + t as u32) as usize],
                ),
            };
            let Some(h) = self.fingerprint(&rep.fields, first, seed) else {
                continue;
            };
            if let Some(reuse) = reuse {
                if let Some(&at) = self.buffers.sources.get(&h) {
                    if let Some(key) = inputs {
                        recent[key.slot()] = Some((key, Match::Source(at)));
                    }
                    self.copy_source(reuse, first, at);
                    continue;
                }
            }
            if let Some(&idx) = self.buffers.seen.get(&h) {
                if let Some(key) = inputs {
                    recent[key.slot()] = Some((key, Match::Sent(idx)));
                }
                targets.push((first, idx));
                continue;
            }
            let start = body.len();
            if count > 0 {
                body.push(b',');
            }
            body.extend_from_slice(b"{\"__typename\":");
            if !rep.send_as.is_empty() {
                body.extend_from_slice(&rep.send_as);
            } else if typename != NO_FIELD
                && self.arena.cells[(first + typename as u32) as usize] != Cell::Missing
            {
                let tn = self.arena.cells[(first + typename as u32) as usize];
                write_cell_raw(&self.arena, tn, body);
            } else if rep.types.len() == 1 {
                crate::fast_exec::program::json_string(body, self.schema.type_name(rep.types[0]));
            } else {
                body.truncate(start);
                continue;
            }
            if !self.write_fields(&rep.fields, first, body, true) {
                body.truncate(start);
                continue;
            }
            body.push(b'}');
            self.buffers.seen.insert(h, count);
            if let Some(key) = inputs {
                recent[key.slot()] = Some((key, Match::Sent(count)));
            }
            targets.push((first, count));
            count += 1;
        }
        self.buffers.found = found;
        count
    }

    #[inline]
    fn copy_source(&mut self, reuse: &crate::fast_exec::program::Reuse, first: u32, at: u64) {
        let source = &reuse.sources[(at >> 32) as usize];
        for (&to, &cell) in reuse.copy.iter().zip(source.copy.iter()) {
            self.arena.cells[(first + to as u32) as usize] =
                self.arena.cells[(at as u32 + cell as u32) as usize];
        }
    }

    /// The value of rep field `f` in the object at `first`: its own cell, else the first of
    /// its aliased ones that's there (`RepresentationField::fallbacks`), with the field it was
    /// read as: what's below it is laid out as that one's
    #[inline]
    pub(crate) fn rep_cell<'f>(
        &self,
        f: &'f RepresentationField,
        first: u32,
    ) -> (Cell, &'f RepresentationField) {
        if f.field == NO_FIELD {
            return (Cell::Missing, f);
        }
        let cell = self.arena.cells[(first + f.field as u32) as usize];
        if cell != Cell::Missing || f.fallbacks.is_empty() {
            return (cell, f);
        }
        f.fallbacks
            .iter()
            .map(|a| (self.arena.cells[(first + a.field as u32) as usize], a))
            .find(|c| c.0 != Cell::Missing)
            .unwrap_or((Cell::Missing, f))
    }

    /// Writes `,"name":value` for each field; `false` when a key field is missing. A null one
    /// goes as `null`, the subgraph decides what that finds.
    pub(crate) fn write_fields(
        &self,
        fields: &[RepresentationField],
        first: u32,
        body: &mut Vec<u8>,
        comma: bool,
    ) -> bool {
        let mut comma = comma;
        for f in fields {
            let (cell, f) = self.rep_cell(f, first);
            if cell == Cell::Missing && !f.nullable {
                return false;
            }
            if comma {
                body.push(b',');
            }
            comma = true;
            body.extend_from_slice(&f.json_key);
            if !self.write_rep_value(f, cell, body) {
                return false;
            }
        }
        true
    }

    pub(crate) fn write_rep_value(
        &self,
        f: &RepresentationField,
        cell: Cell,
        body: &mut Vec<u8>,
    ) -> bool {
        match cell {
            Cell::Object { class, first } if !f.fields.is_empty() || f.typename => {
                body.push(b'{');
                let mut comma = false;
                let tn_field = self.program.classes[class as usize].typename;
                if f.typename {
                    if tn_field == NO_FIELD {
                        return false;
                    }
                    body.extend_from_slice(b"\"__typename\":");
                    write_cell_raw(
                        &self.arena,
                        self.arena.cells[(first + tn_field as u32) as usize],
                        body,
                    );
                    comma = true;
                }
                if !self.write_fields(&f.fields, first, body, comma) {
                    return false;
                }
                if !f.on.is_empty() {
                    let ty = self.type_of(first, tn_field);
                    for (types, fields) in f.on.iter() {
                        if types.binary_search(&ty).is_ok()
                            && !self.write_fields(fields, first, body, true)
                        {
                            return false;
                        }
                    }
                }
                body.push(b'}');
                true
            }
            Cell::List { start, len } => {
                body.push(b'[');
                for i in 0..len {
                    if i > 0 {
                        body.push(b',');
                    }
                    let item = self.arena.items[(start + i) as usize];
                    if !self.write_rep_value(f, item, body) {
                        return false;
                    }
                }
                body.push(b']');
                true
            }
            cell => {
                write_cell_raw(&self.arena, cell, body);
                true
            }
        }
    }

    /// A hash of what `write_fields` writes for these fields, without writing it, mixed into
    /// `h`. `None` where `write_fields` fails.
    pub(crate) fn fingerprint(
        &self,
        fields: &[RepresentationField],
        first: u32,
        mut h: u64,
    ) -> Option<u64> {
        for f in fields {
            let (cell, f) = self.rep_cell(f, first);
            if cell == Cell::Missing && !f.nullable {
                return None;
            }
            h = self.fingerprint_value(f, cell, h)?;
        }
        Some(h)
    }

    /// `fingerprint` of what `write_rep_value` writes
    pub(crate) fn fingerprint_value(
        &self,
        f: &RepresentationField,
        cell: Cell,
        h: u64,
    ) -> Option<u64> {
        match cell {
            Cell::Object { class, first } if !f.fields.is_empty() || f.typename => {
                let tn_field = self.program.classes[class as usize].typename;
                let mut h = mix(h, 1);
                if f.typename {
                    if tn_field == NO_FIELD {
                        return None;
                    }
                    let tn = self.arena.cells[(first + tn_field as u32) as usize];
                    h = mix_cell(&self.arena, h, tn);
                }
                h = self.fingerprint(&f.fields, first, h)?;
                if !f.on.is_empty() {
                    let ty = self.type_of(first, tn_field);
                    for (types, fields) in f.on.iter() {
                        if types.binary_search(&ty).is_ok() {
                            h = self.fingerprint(fields, first, h)?;
                        }
                    }
                }
                Some(mix(h, 2))
            }
            Cell::List { start, len } => {
                let mut h = mix(h, LIST | len as u64);
                for i in 0..len {
                    let item = self.arena.items[(start + i) as usize];
                    h = self.fingerprint_value(f, item, h)?;
                }
                Some(h)
            }
            cell => Some(mix_cell(&self.arena, h, cell)),
        }
    }
}

/// The rep for the type whose name is `n` (its raw JSON, quotes and all), and which of the
/// rep's names that is
#[inline]
pub(crate) fn rep_by_name(reps: &[RepresentationTemplate], n: &[u8]) -> Option<(usize, usize)> {
    reps.iter()
        .enumerate()
        .find_map(|(r, rep)| Some((r, rep.names.iter().position(|t| &**t == n)?)))
}

/// Where the fingerprint of an entity starts when its `__typename` is name `k` of rep `r`: those
/// bytes are known, so they aren't hashed for every entity. `1 << 63` keeps it apart from what
/// `mix_cell` mixes in for a cell (small tags, or keyed hashes nobody can aim at it)
#[inline]
pub(crate) fn named_seed(r: usize, k: usize) -> u64 {
    mix(r as u64, 1 << 63 | k as u64)
}

/// A list's tag, its length below: apart from the small tags of the other cells, so a list's
/// length never reads as the cell after it (`[null,[null,null,null,null]]` and
/// `[[null,null,null,null],null]` hashed the same when a list was `3 + len` and null `7`)
const LIST: u64 = 1 << 62;

#[inline]
pub(crate) fn mix(h: u64, v: u64) -> u64 {
    let x = (h ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x ^ (x >> 29)
}

/// Mixes in what `write_cell_raw` writes for `cell`
#[inline]
pub(crate) fn mix_cell(arena: &Arena, h: u64, cell: Cell) -> u64 {
    match cell {
        Cell::Raw(span) => mix(h, hash(arena.json(span))),
        Cell::True => mix(h, 5),
        Cell::False => mix(h, 6),
        Cell::List { start, len } => mix_list(arena, h, start, len),
        _ => mix(h, 7),
    }
}

/// Lists in keys are rare: kept out of `mix_cell` so that one stays inlined
#[cold]
#[inline(never)]
pub(crate) fn mix_list(arena: &Arena, h: u64, start: u32, len: u32) -> u64 {
    let mut h = mix(h, LIST | len as u64);
    for i in 0..len {
        h = mix_cell(arena, h, arena.items[(start + i) as usize]);
    }
    h
}

/// A keyed hash, its keys random per process. A hit is never checked against the bytes, so
/// nobody may be able to build two values that hash the same: with a fixed hash a subgraph
/// value picked by a user could make one entity take another's data.
pub(crate) fn hash(bytes: &[u8]) -> u64 {
    static KEYS: std::sync::LazyLock<ahash::RandomState> =
        std::sync::LazyLock::new(ahash::RandomState::new);
    KEYS.hash_one(bytes)
}

#[cfg(test)]
mod tests {
    #[test]
    fn values_built_to_collide_dont() {
        // these two hashed the same under the old unkeyed FNV
        assert_ne!(
            super::hash(br#""user-000000001""#),
            super::hash(br#""ku2637y0~J;[0)""#)
        );
    }
}
