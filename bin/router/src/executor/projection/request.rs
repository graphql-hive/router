//! Entity representations: what goes into an entity request's `representations`, read from
//! the store cell by cell, each distinct entity once.

use crate::executor::execution::entity_reuse::SourceObject;
use crate::executor::execution::plan::{write_cell_raw, EntityTarget, OperationRun};
use crate::executor::response::storage::{Arena, Cell, Span};
use crate::fast_exec::program::{
    Alias, RepresentationField, RepresentationTemplate, Reuse, NO_FIELD,
};

/// How to fill an entity target.
#[derive(Clone, Copy)]
enum Action<'a> {
    /// Copied from an object the response already has
    Copy(&'a Reuse, SourceObject),
    /// Sent as the representation at this index
    Send(u32),
}

/// The cells of an entity that decide its representation: `__typename` and up to three scalar
/// key fields (repeating `__typename` when there are fewer). The parser copies a repeated
/// object instead of reading it again, so equal entities often have the very same spans:
/// comparing the spans then finds them without hashing their values.
#[derive(Clone, Copy, PartialEq, Eq)]
struct EntityKeyCells([Span; 4]);

const _: () = assert!(EntityKeyCells::CACHE_SIZE.is_power_of_two());

impl EntityKeyCells {
    /// Recent inputs kept, by `slot`. A power of two.
    const CACHE_SIZE: usize = 16;
    /// Fewer targets than this aren't worth reading the inputs of
    const MIN_TARGETS: usize = 16;

    /// The cells to compare for the alias's entities, `None` when its reps aren't that simple
    fn slots(reps: &[RepresentationTemplate], typename: u16, targets: usize) -> Option<[u16; 4]> {
        if targets < Self::MIN_TARGETS || typename == NO_FIELD {
            return None;
        }
        let [rep] = reps else {
            return None;
        };
        if !(1..=3).contains(&rep.fields.len()) {
            return None;
        }
        let mut slots = [typename; 4];
        for (slot, f) in slots[1..].iter_mut().zip(&rep.fields) {
            let scalar = f.field != NO_FIELD
                && f.fallbacks.is_empty()
                && f.fields.is_empty()
                && f.on.is_empty()
                && !f.typename;
            if !scalar {
                return None;
            }
            *slot = f.field;
        }
        Some(slots)
    }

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
        let hash = self.0[1].start.wrapping_mul(0x9e3779b9);
        (hash >> (u32::BITS - Self::CACHE_SIZE.ilog2())) as usize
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
        targets: &mut Vec<EntityTarget>,
    ) -> u32 {
        self.buffers.seen.clear();
        let mut found = std::mem::take(&mut self.buffers.found);
        if !walked {
            found.clear();
            for path in alias.paths.iter() {
                self.walk(path, &mut found);
            }
        }
        let typename = self.program.classes[alias.class as usize].typename;
        // never once something failed: what's in the response may be missing or partial
        let reuse = alias.reuse.as_deref().filter(|_| !self.buffers.failed);
        if let Some(reuse) = reuse {
            self.index_sources(alias, reuse);
        }
        let slots = EntityKeyCells::slots(&alias.reps, typename, found.len());
        let mut recent = [None; EntityKeyCells::CACHE_SIZE];
        for &cell in &found {
            let Cell::Object { first, .. } = cell else {
                continue;
            };
            let key = slots
                .and_then(|s| EntityKeyCells::read(&self.arena, first, &s))
                .map(|inputs| (inputs, inputs.slot()));
            let hit = key.and_then(|(inputs, slot)| match recent[slot] {
                Some((saved, action)) if saved == inputs => Some(action),
                _ => None,
            });
            let action = match hit {
                Some(action) => action,
                None => {
                    let Some(action) = self.target_action(alias, reuse, typename, first, body)
                    else {
                        continue;
                    };
                    if let Some((inputs, slot)) = key {
                        recent[slot] = Some((inputs, action));
                    }
                    action
                }
            };
            match action {
                Action::Copy(reuse, from) => self.copy_from_source(reuse, first, from),
                Action::Send(index) => targets.push(EntityTarget {
                    object: first,
                    entity: index,
                }),
            }
        }
        self.buffers.found = found;
        self.buffers.seen.len() as u32
    }

    /// What the target at `first` comes to: copied from a reuse source, a representation
    /// already sent, or a new one written into `body`. `None` when it
    /// can't be sent (its rep is off, or it can't be named or misses a key field).
    #[inline]
    fn target_action<'a>(
        &mut self,
        alias: &Alias,
        reuse: Option<&'a Reuse>,
        typename: u16,
        first: u32,
        body: &mut Vec<u8>,
    ) -> Option<Action<'a>> {
        let (r, named) = match self.typename(first, typename) {
            Some(name) => {
                let (r, k) = rep_by_name(&alias.reps, name)?;
                (r, Some(k))
            }
            None if alias.reps.len() == 1 => (0, None),
            None => return None,
        };
        let rep = &alias.reps[r];
        if !self.conditions_met(&rep.when) {
            return None; // everything its type is asked here is switched off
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
        let h = self.fingerprint(&rep.fields, first, seed)?;
        if let Some(reuse) = reuse {
            if let Some(&from) = self.buffers.sources.get(&h) {
                return Some(Action::Copy(reuse, from));
            }
        }
        if let Some(&index) = self.buffers.seen.get(&h) {
            return Some(Action::Send(index));
        }
        let index = self.buffers.seen.len() as u32;
        if !self.write_representation(rep, typename, first, index > 0, body) {
            return None;
        }
        self.buffers.seen.insert(h, index);
        Some(Action::Send(index))
    }

    /// Writes `{"__typename":…,<fields>}` for the entity at `first`, after a comma when
    /// `comma`. Writes nothing and returns `false` when it can't name the type or a key field
    /// is missing.
    pub(crate) fn write_representation(
        &self,
        rep: &RepresentationTemplate,
        typename: u16,
        first: u32,
        comma: bool,
        body: &mut Vec<u8>,
    ) -> bool {
        let start = body.len();
        if comma {
            body.push(b',');
        }
        body.extend_from_slice(b"{\"__typename\":");
        let own = (typename != NO_FIELD)
            .then(|| self.arena.cells[(first + typename as u32) as usize])
            .filter(|&cell| cell != Cell::Missing);
        let named = if !rep.send_as.is_empty() {
            body.extend_from_slice(&rep.send_as);
            true
        } else if let Some(cell) = own {
            write_cell_raw(&self.arena, cell, body);
            true
        } else if let [ty] = *rep.types {
            crate::executor::json_writer::json_string(body, self.schema.type_name(ty));
            true
        } else {
            false
        };
        if !named || !self.write_fields(&rep.fields, first, body, true) {
            body.truncate(start);
            return false;
        }
        body.push(b'}');
        true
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
                let typename_cell = self.program.classes[class as usize].typename;
                if f.typename {
                    if typename_cell == NO_FIELD {
                        return false;
                    }
                    body.extend_from_slice(b"\"__typename\":");
                    write_cell_raw(
                        &self.arena,
                        self.arena.cells[(first + typename_cell as u32) as usize],
                        body,
                    );
                    comma = true;
                }
                if !self.write_fields(&f.fields, first, body, comma) {
                    return false;
                }
                if !f.on.is_empty() {
                    let ty = self.type_of(first, typename_cell);
                    for on in f.on.iter() {
                        if on.types.binary_search(&ty).is_ok()
                            && !self.write_fields(&on.fields, first, body, true)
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
                let typename_cell = self.program.classes[class as usize].typename;
                let mut h = mix(h, 1);
                if f.typename {
                    if typename_cell == NO_FIELD {
                        return None;
                    }
                    let typename = self.arena.cells[(first + typename_cell as u32) as usize];
                    h = mix_cell(&self.arena, h, typename);
                }
                h = self.fingerprint(&f.fields, first, h)?;
                if !f.on.is_empty() {
                    let ty = self.type_of(first, typename_cell);
                    for on in f.on.iter() {
                        if on.types.binary_search(&ty).is_ok() {
                            h = self.fingerprint(&on.fields, first, h)?;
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
/// length never reads as the cell after it, and `[null,[null,null,null,null]]` and
/// `[[null,null,null,null],null]` hash apart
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
        // these two hash the same under an unkeyed FNV
        assert_ne!(
            super::hash(br#""user-000000001""#),
            super::hash(br#""ku2637y0~J;[0)""#)
        );
    }
}
