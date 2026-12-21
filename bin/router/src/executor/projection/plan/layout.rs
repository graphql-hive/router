//! Client layouts: per (selection, store class, concrete type), the response keys in the order
//! the spec's field collection gives them, each with its store cell, its condition and what
//! kind of value it is. The writer (`projection/response.rs`) walks these, never the data.

use crate::fast_exec::program::{quoted, Builder, NEVER, NO_CLASS, NO_FIELD};
use crate::query_planner::planner::op::{Sel, Span};
use crate::query_planner::planner::plan::FragRef;
use crate::query_planner::planner::schema::{Kind, Schema, TypeId, F_SAME, LIST_SHIFT, NONE};
use std::num::NonZeroU32;

/// `"key":` padded to a fixed window, written with one fixed-size copy
pub const KEY_WINDOW: usize = 24;

/// One object of the client response. Shared by every concrete type that ends up with the same
/// entries, so the writer gets the type from the child list.
pub struct ObjectLayout {
    /// All descendant selections have fixed keys, slots and concrete types.
    pub fixed: bool,
    pub entries: Box<[FieldLayout]>,
    /// Slots of keys that may be written at more than one place (see
    /// `FieldLayout::duplicate_slot`)
    pub duplicate_slot_count: u16,
    /// The `@defer` fragments written right in this object
    pub anchors: Box<[DeferAnchor]>,
    /// (entry, field name) for the entries whose key is an alias, by entry: null errors name
    /// the field
    pub aliased: Box<[(u16, Box<str>)]>,
}

impl ObjectLayout {
    /// The field name of entry `i`, its key when it isn't aliased
    pub fn field_name<'a>(&'a self, i: usize, e: &'a FieldLayout) -> &'a str {
        // sorted by entry
        match self.aliased.binary_search_by_key(&i, |a| a.0 as usize) {
            Ok(at) => &self.aliased[at].1,
            Err(_) => e.response_key(),
        }
    }
}

/// A `@defer` fragment in an object: each object it applies to is one deferred part
pub struct DeferAnchor {
    /// Index into `ExecutionProgram::blocks`
    pub block: u32,
    /// The condition the fragment sits under, its own block left out. `None` when it always
    /// holds.
    pub cond: Option<NonZeroU32>,
    /// The object types it applies to (`ExecutionProgram::guards`), `None` for every type
    pub types: Option<NonZeroU32>,
}

/// `FieldLayout::duplicate_slot` of a key written at one place
const NO_DUP: u16 = u16::MAX;

/// What the writer can emit without checking conditions, guards, duplicates or concrete
/// types, decided when the layout is built. Anything but `General` has a short key, a store
/// cell, no condition, no type guard and no duplicate slot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Direct {
    General,
    /// A scalar (built-in or custom) that isn't a list
    Scalar,
    /// An object of one visible concrete type whose layout (`ExecutionProgram::layouts[id]`)
    /// is `fixed`
    Object(u32),
    /// A list of such objects
    ObjectList(u32),
}

/// Encoded `,"key":`. The writer replaces the first comma with `{`.
#[derive(Clone)]
pub(crate) enum ResponseKey {
    Inline([u8; KEY_WINDOW], u8),
    Long(Box<[u8]>),
}

#[derive(Clone)]
pub struct FieldLayout {
    pub(crate) key: ResponseKey,
    pub direct: Direct,
    pub kind: EntryKind,
    /// List depth of the field's type
    pub list_depth: u8,
    /// Bit `i`: level `i` is non-null (0 the field, `depth` the items)
    pub non_null_mask: u16,
    /// The cell in the store class, `NO_FIELD` when nothing writes it. Read it with `cell`,
    /// unless the entry is `Direct`, which always has one. It isn't an `Option<u16>` because
    /// that would take the struct past 64 bytes.
    pub(crate) cell_index: u16,
    /// The condition it's written under (`ExecutionProgram::conds`), `None` when it always is
    pub cond: Option<NonZeroU32>,
    /// The object types it's written for (`ExecutionProgram::guards`), `None` for every type
    pub type_guard: Option<NonZeroU32>,
    /// A key that may be written at more than one place is only written at its first place
    /// that holds: this is the slot that says it's been written, `NO_DUP` for a key written
    /// at one place. Read it with `duplicate_slot`, it's a `u16` for the same reason as
    /// `cell_index`.
    duplicate_slot: u16,
}

// the writer walks entries one after another: keep each within a cache line
const _: () = assert!(std::mem::size_of::<FieldLayout>() == 64);

/// What kind of value an entry holds, with what the writer needs to write it
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EntryKind {
    /// `__typename`: the concrete type's name, no store cell
    Typename,
    /// A built-in scalar, or the root's introspection value written as it was put in
    Scalar,
    /// A custom scalar: any JSON, objects and lists too
    CustomScalar,
    /// An enum, its values `ExecutionProgram::enums[id]`
    Enum(u32),
    /// An object, its layout and type `ExecutionProgram::children[id]`
    Object(u32),
}

impl EntryKind {
    #[inline(always)]
    pub fn is_scalar(self) -> bool {
        matches!(self, EntryKind::Scalar | EntryKind::CustomScalar)
    }

    /// The `ExecutionProgram::children` index of an object entry
    #[inline(always)]
    pub fn children(self) -> Option<u32> {
        match self {
            EntryKind::Object(c) => Some(c),
            _ => None,
        }
    }
}

pub struct Children {
    /// The layout, one for every concrete type
    pub layout: u32,
    /// The field's type: the value is one of its `Schema::possible_all`. `NONE` where the
    /// store keeps no objects.
    pub ty: TypeId,
}

/// A field's definition on a type: (return type, name, list depth, non-null levels). Compared
/// as a whole, so two definitions are equal only when every part is.
type Shape = (TypeId, u32, u8, u16);

/// Stands for "the same definition on every type"
const SAME_SHAPE: Shape = (NONE, NONE, 0, 0);

/// The definition of field `name` on `t`, `None` when `t` has no such field
#[inline]
fn field_shape_signature(s: &Schema, t: TypeId, name: u32) -> Option<Shape> {
    if name == s.typename {
        return Some((NONE, name, 0, 1));
    }
    let f = &s.fields[s.field(t, name)? as usize];
    Some((f.ret, name, f.flags >> LIST_SHIFT, f.non_null))
}

/// The indices of the bits set in `mask`, ascending
fn set_bits(mask: &[u64]) -> impl Iterator<Item = usize> + '_ {
    mask.iter().enumerate().flat_map(|(wi, &word)| {
        let mut bits = word;
        std::iter::from_fn(move || {
            if bits == 0 {
                return None;
            }
            let b = wi * 64 + bits.trailing_zeros() as usize;
            bits &= bits - 1;
            Some(b)
        })
    })
}

/// Clears every bit of `mask` after bit `b`
fn clear_after(mask: &mut [u64], b: usize) {
    let (word, bit) = (b / 64, b % 64);
    if bit < 63 {
        mask[word] &= (1u64 << (bit + 1)) - 1;
    }
    for v in &mut mask[word + 1..] {
        *v = 0;
    }
}

/// The occurrence of the first place in `mask`. A mask always has one: types only get a part
/// for the places they have.
fn first_place(mask: &[u64], key_places: &[(u32, u32)]) -> usize {
    let b = set_bits(mask).next().expect("a part has a place");
    key_places[b].1 as usize
}

/// The types a key's places apply to the same way: one entry each
struct Part {
    /// where its place mask starts in `LayoutBufs::words`
    at: u32,
    def: Shape,
    types: Vec<TypeId>,
}

/// Adds `t` to the part with places `mask` and definition `def`, a new one when none has them
fn add_part(parts: &mut Vec<Part>, words: &mut Vec<u64>, mask: &[u64], def: Shape, t: TypeId) {
    let w = mask.len();
    match parts
        .iter_mut()
        .find(|p| p.def == def && words[p.at as usize..][..w] == *mask)
    {
        Some(p) => p.types.push(t),
        None => {
            parts.push(Part {
                at: words.len() as u32,
                def,
                types: vec![t],
            });
            words.extend_from_slice(mask);
        }
    }
}

/// A key as the layout's entries get it
struct LayoutKey<'k> {
    name: &'k str,
    /// the store cell, `NO_FIELD` when nothing writes it
    cell: u16,
    child_class: u32,
}

/// What `layout` has emitted so far
struct Emit<'b, 'n> {
    /// entries in the order they were made, and (place, entry) to put them in place order
    pending_entries: &'b mut Vec<Option<FieldLayout>>,
    placed: &'b mut Vec<(u32, u32)>,
    sub: &'b mut Vec<(u32, u32)>,
    /// (entry, field name) of the aliased entries
    aliased: Vec<(u32, &'n str)>,
    dups: u16,
    /// the duplicate slot of the key being emitted, once one is needed
    key_dup: Option<u16>,
}

/// `layout`'s buffers, one set per nesting depth (a layout builds its children's layouts
/// in the middle of its own)
#[derive(Default)]
pub(crate) struct LayoutBufs {
    /// (field, condition, type set) per place
    occurrences: Vec<(u32, u32, u32)>,
    /// (fragment, condition, type set) of the spreads walked so far
    spreads: graphql_tools::lex::FxMap<(u32, u32, u32), ()>,
    /// entries, and (place, entry) to put them in place order
    pending_entries: Vec<Option<FieldLayout>>,
    placed: Vec<(u32, u32)>,
    places: Vec<usize>,
    sub: Vec<(u32, u32)>,
    /// (key, place) pairs
    by_key: Vec<(u32, u32)>,
    parts: Vec<Part>,
    /// the parts' place masks, one bit per place of the key, 64 places a word
    words: Vec<u64>,
}

impl<'a, 's, 'o> Builder<'a, 's, 'o> {
    /// `g` deduped already. Sets as written, not where: a selection repeated in the document
    /// shares its layouts.
    pub(crate) fn group(&mut self, g: &[(u32, u32)]) -> u32 {
        let g: Vec<(u32, u32)> = g.iter().map(|&(set, c)| (self.canon(set), c)).collect();
        if let Some(&id) = self.groups.get(&g) {
            return id;
        }
        let id = self.group_list.len() as u32;
        self.groups.insert(g.clone(), id);
        self.group_list.push(g);
        id
    }

    /// The first set with the same selections as `set`: same fields (with their whole
    /// sub-selections), fragments and conditions
    pub(crate) fn canon(&mut self, set: u32) -> u32 {
        // `@defer` fragments are told apart by where they're written
        if self.has_defer {
            return set;
        }
        let known = self.canon_sets[set as usize];
        if known != NONE {
            return known;
        }
        // the parser's content id: same fields, fragments and conditions as written
        let sig = self.op.set_sig[set as usize];
        let c = *self.canon_ids.entry(sig).or_insert(set);
        self.canon_sets[set as usize] = c;
        c
    }

    /// The type set `t` (a type condition) leaves of `tset`, `None` when it leaves nothing
    fn narrow(&mut self, tset: u32, cond: Span) -> Option<u32> {
        let t = self.cond_type(cond);
        if t == NONE {
            return None;
        }
        let ret = self.pos_ret;
        if let Some(&n) = self.narrowed.get(&(ret, tset, t)) {
            return n;
        }
        let n = self.narrow_new(tset, t);
        self.narrowed.insert((ret, tset, t), n);
        n
    }

    fn narrow_new(&mut self, tset: u32, t: TypeId) -> Option<u32> {
        let base: &[TypeId] = if tset == 0 {
            self.pos_types
        } else {
            &self.guards[tset as usize]
        };
        // both sorted: walk the shorter, look each up in the longer. Written types, so an
        // interface object interface nothing implements keeps itself
        let objs = self.s.written_types(t);
        let (short, long) = if objs.len() < base.len() {
            (objs, base)
        } else {
            (base, objs)
        };
        let kept: Box<[TypeId]> = short
            .iter()
            .copied()
            .filter(|o| long.binary_search(o).is_ok())
            .collect();
        if kept.len() == base.len() {
            return Some(tset);
        }
        if kept.is_empty() {
            return None;
        }
        Some(self.guard(kept))
    }

    fn guard(&mut self, types: Box<[TypeId]>) -> u32 {
        if let Some(&id) = self.guard_ids.get(&types) {
            return id;
        }
        let id = self.guards.len() as u32;
        self.guards.push(types.clone());
        self.guard_ids.insert(types, id);
        id
    }

    /// The fields of `group`, in document order: (field, condition, type set). A fragment
    /// spread again under the same condition and types adds nothing new (its fields are all
    /// in place already, first), so it's walked once: `spreads` has the ones walked. Without
    /// that, fragments that spread the next one twice grow the walk 2^depth.
    fn collect(
        &mut self,
        set: u32,
        cond: u32,
        tset: u32,
        out: &mut Vec<(u32, u32, u32)>,
        spreads: &mut graphql_tools::lex::FxMap<(u32, u32, u32), ()>,
    ) {
        let op = self.op;
        for &sel in op.set(set) {
            match sel {
                Sel::Field(fid) => {
                    let c = self.dirs(op.fields[fid as usize].dirs);
                    let c = self.and(cond, c);
                    if c != NEVER {
                        out.push((fid, c, tset));
                    }
                }
                Sel::Inline(i) => {
                    let inl = &op.inlines[i as usize];
                    let ts = match inl.cond {
                        Some(tc) => match self.narrow(tset, tc) {
                            Some(ts) => ts,
                            None => continue,
                        },
                        None => tset,
                    };
                    let c = self.dirs(inl.dirs);
                    let mut c = self.and(cond, c);
                    if c == NEVER {
                        continue;
                    }
                    if self.has_defer {
                        c = self.defer_block(FragRef::Inline(i), inl.dirs, c, ts);
                    }
                    self.collect(inl.set, c, ts, out, spreads);
                }
                Sel::Spread(sp) => {
                    let spread = &op.spreads[sp as usize];
                    let frag = &op.frags[spread.frag as usize];
                    let Some(ts) = self.narrow(tset, frag.cond) else {
                        continue;
                    };
                    let dirs = spread.dirs;
                    let c = self.dirs(dirs);
                    let mut c = self.and(cond, c);
                    if c == NEVER {
                        continue;
                    }
                    if self.has_defer {
                        // each `@defer` spread is a block of its own: walk them all
                        c = self.defer_block(FragRef::Spread(sp), dirs, c, ts);
                    } else if spreads.insert((spread.frag, c, ts), ()).is_some() {
                        continue;
                    }
                    self.collect(frag.set, c, ts, out, spreads);
                }
            }
        }
    }

    fn cond_type(&mut self, cond: Span) -> TypeId {
        if let Some(&t) = self.cond_types.get(&cond.0) {
            return t;
        }
        let t = self.s.type_by_name(self.op.text(cond)).unwrap_or(NONE);
        self.cond_types.insert(cond.0, t);
        t
    }

    /// The client layout of `group` read from objects of `class` at a field of type `ret`: one
    /// for every concrete type there. Entries that only some types get are kept to them.
    pub(crate) fn layout(&mut self, group: u32, class: u32, ret: TypeId) -> u32 {
        if let Some(&id) = self.layout_ids.get(&(group, class, ret)) {
            return id;
        }
        let op = self.op;
        let types = self.s.written_types(ret);
        let saved_types = std::mem::replace(&mut self.pos_types, types);
        let saved_ret = std::mem::replace(&mut self.pos_ret, ret);
        let mut buffers = self.layout_bufs.pop().unwrap_or_default();
        let LayoutBufs {
            occurrences,
            spreads,
            pending_entries,
            placed,
            places,
            sub,
            by_key,
            parts,
            words,
        } = &mut *buffers;
        occurrences.clear();
        spreads.clear();
        for i in 0..self.group_list[group as usize].len() {
            let (set, cond) = self.group_list[group as usize][i];
            self.collect(set, cond, 0, occurrences, spreads);
        }
        let anchors = std::mem::take(&mut self.anchors).into_boxed_slice();
        let id = self.layouts.len() as u32;
        self.layout_ids.insert((group, class, ret), id);
        self.layouts.push(ObjectLayout {
            fixed: false,
            entries: Box::new([]),
            duplicate_slot_count: 0,
            anchors,
            aliased: Box::new([]),
        });
        pending_entries.clear();
        placed.clear();
        // each key once, with all its places in document order: (key, place) sorted. Entries
        // are put back in place order at the end, so the keys' order here doesn't matter. An
        // abstract type nothing implements has no objects: nothing to write.
        by_key.clear();
        if !self.pos_types.is_empty() {
            by_key.extend(
                occurrences
                    .iter()
                    .enumerate()
                    .map(|(i, o)| (op.fields[o.0 as usize].key, i as u32)),
            );
            by_key.sort_unstable();
        }
        let mut out = Emit {
            pending_entries,
            placed,
            sub,
            aliased: Vec::new(),
            dups: 0,
            key_dup: None,
        };
        let mut g = 0;
        while g < by_key.len() {
            let k = by_key[g].0;
            let end = g + by_key[g..].iter().take_while(|e| e.0 == k).count();
            let key_places = &by_key[g..end];
            g = end;
            let cell = self.field_of(class, k);
            let key = LayoutKey {
                name: op.keys.name(k),
                cell,
                child_class: if cell == NO_FIELD {
                    NO_CLASS
                } else {
                    self.classes_out[class as usize].keys[cell as usize].child
                },
            };
            out.key_dup = None;
            let same_def = self.same_def(key_places, occurrences);
            let guarded = key_places.iter().any(|e| occurrences[e.1 as usize].2 != 0);
            // Fast paths, one entry for the whole key: no guards on a definition every type
            // agrees on, or a single guard that names exactly where to write it
            let direct = if !guarded && same_def {
                Some((0, self.pos_types[0]))
            } else if guarded && key_places.len() == 1 {
                let guard = occurrences[key_places[0].1 as usize].2;
                let types = &self.guards[guard as usize];
                (same_def || types.len() == 1).then(|| (guard, types[0]))
            } else {
                None
            };
            places.clear();
            if let Some((guard, representative)) = direct {
                places.extend(key_places.iter().map(|e| e.1 as usize));
                self.emit(&mut out, occurrences, &key, places, guard, representative);
                continue;
            }
            parts.clear();
            words.clear();
            self.select_parts(key_places, occurrences, same_def, parts, words);
            let w = key_places.len().div_ceil(64);
            for part in parts.drain(..) {
                places.clear();
                let mask = &words[part.at as usize..][..w];
                places.extend(set_bits(mask).map(|b| key_places[b].1 as usize));
                let (guard, representative) = self.part_guard(part.types);
                self.emit(&mut out, occurrences, &key, places, guard, representative);
            }
        }
        let Emit {
            pending_entries,
            placed,
            aliased,
            dups,
            ..
        } = out;
        placed.sort_unstable();
        // entries move to place order: their aliases go with them
        let aliased: Box<[(u16, Box<str>)]> = placed
            .iter()
            .enumerate()
            .filter_map(|(at, &(_, x))| {
                // pushed as the entries were: sorted by entry
                let a = aliased.binary_search_by_key(&x, |a| a.0).ok()?;
                Some((at as u16, aliased[a].1.into()))
            })
            .collect();
        let entries: Box<[FieldLayout]> = placed
            .iter()
            .map(|&(_, x)| pending_entries[x as usize].take().unwrap())
            .collect();
        let l = &mut self.layouts[id as usize];
        l.fixed = entries.iter().all(|e| e.direct != Direct::General);
        l.aliased = aliased;
        l.entries = entries;
        l.duplicate_slot_count = dups;
        self.layout_bufs.push(buffers);
        self.pos_types = saved_types;
        self.pos_ret = saved_ret;
        id
    }

    /// Whether every place of a key has the same definition on every type. One key may be
    /// different fields on different types (`... on A { v: a } ... on B { v: b }`); one name
    /// is the same definition when the field is the type's own (an object type), or the schema
    /// says every implementation agrees.
    fn same_def(&self, key_places: &[(u32, u32)], occurrences: &[(u32, u32, u32)]) -> bool {
        let name_at = |e: &(u32, u32)| self.op.fields[occurrences[e.1 as usize].0 as usize].name;
        let name = name_at(&key_places[0]);
        key_places.iter().all(|e| name_at(e) == name)
            && (name == self.s.typename
                || self.pos_types.len() == 1
                || self
                    .s
                    .field(self.pos_ret, name)
                    .is_some_and(|f| self.s.fields[f as usize].flags & F_SAME != 0))
    }

    /// The definition of the key's field on `t` at the first place of `mask`, `None` when `t`
    /// has no such field
    fn part_shape(
        &self,
        same_def: bool,
        mask: &[u64],
        key_places: &[(u32, u32)],
        occurrences: &[(u32, u32, u32)],
        t: TypeId,
    ) -> Option<Shape> {
        if same_def {
            return Some(SAME_SHAPE);
        }
        let name = self.op.fields[occurrences[first_place(mask, key_places)].0 as usize].name;
        field_shape_signature(self.s, t, name)
    }

    /// Splits a key's places into `parts`: the types that get the same places with the same
    /// definition. Place masks are `key_places.len().div_ceil(64)` words, a bit per place.
    fn select_parts(
        &mut self,
        key_places: &[(u32, u32)],
        occurrences: &[(u32, u32, u32)],
        same_def: bool,
        parts: &mut Vec<Part>,
        words: &mut Vec<u64>,
    ) {
        let op = self.op;
        let n = self.pos_types.len();
        let w = key_places.len().div_ceil(64);
        let at = |b: usize| (b / 64, 1u64 << (b % 64));
        // One row of `w` words per type: every type gets the unguarded places, the guarded
        // ones only their types. Row `n`: an object only known as the interface, unguarded
        // places only.
        let mut rows = std::mem::take(&mut self.masks);
        rows.clear();
        rows.resize(w, 0);
        for (b, e) in key_places.iter().enumerate() {
            if occurrences[e.1 as usize].2 == 0 {
                let (word, bit) = at(b);
                rows[word] |= bit;
            }
        }
        let any_all = rows.iter().any(|&v| v != 0);
        if w == 1 {
            rows.resize(n + 1, rows[0]);
        } else {
            for _ in 0..n {
                rows.extend_from_within(0..w);
            }
        }
        // the types a guarded place names; without unguarded places, the only ones that get
        // any
        let mut named = std::mem::take(&mut self.named);
        named.clear();
        for (b, e) in key_places.iter().enumerate() {
            let ts = occurrences[e.1 as usize].2;
            if ts == 0 {
                continue;
            }
            let (word, bit) = at(b);
            for &t in self.guards[ts as usize].iter() {
                if let Ok(x) = self.pos_types.binary_search(&t) {
                    let row = &mut rows[x * w..][..w];
                    if row.iter().all(|&v| v == 0) {
                        named.push(x as u32);
                    }
                    row[word] |= bit;
                }
            }
        }
        // A leaf is only written up to its first place that always holds, later places change
        // nothing: dropping them lets the types that write the same entries share one part.
        // Only for keys of more than 64 places: the others' layouts stay as they were (a part
        // merged to every object type loses its guard, see `part_guard`).
        let leaf = w > 1
            && key_places.iter().all(|e| {
                op.set(op.fields[occurrences[e.1 as usize].0 as usize].set)
                    .is_empty()
            });
        if leaf {
            for row in rows.chunks_exact_mut(w) {
                let unconditional =
                    set_bits(row).find(|&b| occurrences[key_places[b].1 as usize].1 == 0);
                if let Some(b) = unconditional {
                    clear_after(row, b);
                }
            }
        }
        if any_all {
            named.clear();
            named.extend(0..n as u32);
        } else {
            named.sort_unstable();
        }
        for &x in named.iter() {
            let mask = &rows[x as usize * w..][..w];
            let t = self.pos_types[x as usize];
            if let Some(def) = self.part_shape(same_def, mask, key_places, occurrences, t) {
                add_part(parts, words, mask, def, t);
            }
        }
        // an object only known as the interface (an interface object subgraph names it, or no
        // `__typename` came back) gets the unguarded places, with the interface's own
        // definition
        let ret = self.pos_ret;
        if any_all && self.pos_types.binary_search(&ret).is_err() {
            let mask = &rows[n * w..][..w];
            if let Some(def) = self.part_shape(same_def, mask, key_places, occurrences, ret) {
                add_part(parts, words, mask, def, ret);
            }
        }
        self.masks = rows;
        self.named = named;
    }

    /// The type guard of a part and the type its entry is made for. A part of every object
    /// type needs no guard; the interface itself isn't one of them.
    fn part_guard(&mut self, mut types: Vec<TypeId>) -> (u32, TypeId) {
        // objects come first, so `types[0]` is one whenever there is one
        let representative = types[0];
        let ret = self.pos_ret;
        if types.iter().filter(|&&t| t != ret).count() == self.pos_types.len() {
            (0, self.pos_types[0])
        } else {
            types.sort_unstable();
            (self.guard(types.into_boxed_slice()), representative)
        }
    }

    /// Makes the entry of `key` for `representative` and puts it at each of `places`, in document order:
    /// the key is written at its first place that holds
    fn emit(
        &mut self,
        out: &mut Emit<'_, 's>,
        occurrences: &[(u32, u32, u32)],
        key: &LayoutKey,
        places: &[usize],
        type_guard: u32,
        representative: TypeId,
    ) {
        let op = self.op;
        let first = occurrences[places[0]].0;
        let f = &op.fields[first as usize];
        // the sub-selections of every place, each under its own condition
        out.sub.clear();
        out.sub.extend(
            places
                .iter()
                .map(|&i| (op.fields[occurrences[i].0 as usize].set, occurrences[i].1))
                .filter(|&(set, _)| !op.set(set).is_empty()),
        );
        out.sub.dedup();
        // a key whose first place may not hold is written at each place until one that always
        // does, at the first that holds
        let written = places
            .iter()
            .position(|&i| occurrences[i].1 == 0)
            .map_or(places.len(), |p| p + 1);
        let duplicate_slot = if written > 1 {
            *out.key_dup.get_or_insert_with(|| {
                out.dups += 1;
                out.dups - 1
            })
        } else {
            NO_DUP
        };
        // the root's introspection: one value the router puts in the root object
        let intro = self.pos_ret == self.root_ty()
            && crate::fast_exec::program::is_introspection(op, first);
        let Some(template) = self.entry(
            representative,
            f.name,
            key.name,
            key.cell,
            key.child_class,
            out.sub,
            intro,
        ) else {
            return;
        };
        // the root's introspection fields have no name in the schema
        let alias = self
            .s
            .names
            .names
            .get(f.name as usize)
            .copied()
            .filter(|&n| n != key.name);
        let entries = std::iter::repeat_n(template, written);
        for (&i, mut e) in places.iter().zip(entries) {
            if let Some(a) = alias {
                out.aliased.push((out.pending_entries.len() as u32, a));
            }
            e.cond = NonZeroU32::new(occurrences[i].1);
            e.type_guard = NonZeroU32::new(type_guard);
            e.duplicate_slot = duplicate_slot;
            e.direct = self.direct_write(&e);
            out.placed
                .push((i as u32, out.pending_entries.len() as u32));
            out.pending_entries.push(Some(e));
        }
    }

    /// See `Direct`. Children's layouts are built before their parent's entries are placed.
    fn direct_write(&self, e: &FieldLayout) -> Direct {
        if e.cell().is_none()
            || e.cond.is_some()
            || e.type_guard.is_some()
            || e.duplicate_slot().is_some()
            || matches!(e.key, ResponseKey::Long(_))
        {
            return Direct::General;
        }
        let child = match (e.kind, e.list_depth) {
            (EntryKind::Scalar | EntryKind::CustomScalar, 0) => return Direct::Scalar,
            (EntryKind::Object(child), 0 | 1) => &self.children[child as usize],
            _ => return Direct::General,
        };
        if child.ty == NONE
            || !self.layouts[child.layout as usize].fixed
            || self.s.written_types(child.ty) != [child.ty]
            || self.s.types[child.ty as usize].hidden
        {
            Direct::General
        } else if e.list_depth == 0 {
            Direct::Object(child.layout)
        } else {
            Direct::ObjectList(child.layout)
        }
    }

    /// The entry of a field `name` of `ty` with response key `key`, `None` for a field the
    /// schema doesn't have. `intro`: the root's `__schema` or `__type`, written as it was put in.
    #[allow(clippy::too_many_arguments)]
    fn entry(
        &mut self,
        ty: TypeId,
        name: u32,
        key: &str,
        field: u16,
        child_class: u32,
        sub: &[(u32, u32)],
        intro: bool,
    ) -> Option<FieldLayout> {
        let s = self.s;
        let base = FieldLayout {
            key: key_window(key),
            direct: Direct::General,
            kind: EntryKind::Typename,
            list_depth: 0,
            non_null_mask: 1,
            cell_index: field,
            cond: None,
            type_guard: None,
            duplicate_slot: NO_DUP,
        };
        if name == s.typename {
            return Some(base);
        }
        if intro {
            return Some(FieldLayout {
                kind: EntryKind::Scalar,
                non_null_mask: 0,
                ..base
            });
        }
        let fd = &s.fields[s.field(ty, name)? as usize];
        let depth = fd.flags >> LIST_SHIFT;
        let ret = fd.ret;
        let kind = match s.ty(ret).kind {
            Kind::Object | Kind::Interface | Kind::Union => {
                EntryKind::Object(self.children_of(sub, child_class, ret))
            }
            Kind::Other => match s.enums.get(&ret) {
                Some(values) => EntryKind::Enum(match self.enum_ids.get(&ret) {
                    Some(&i) => i,
                    None => {
                        let i = self.enums.len() as u32;
                        self.enums.push(values.iter().map(|v| quoted(v)).collect());
                        self.enum_ids.insert(ret, i);
                        i
                    }
                }),
                None => match s.type_name(ret) {
                    "Int" | "Float" | "String" | "Boolean" | "ID" => EntryKind::Scalar,
                    _ => EntryKind::CustomScalar,
                },
            },
        };
        Some(FieldLayout {
            kind,
            list_depth: depth,
            non_null_mask: fd.non_null,
            ..base
        })
    }

    /// The `Children` index of the objects of type `ret` read from `child_class` with the
    /// selections `sub`; builds their layout the first time
    fn children_of(&mut self, sub: &[(u32, u32)], child_class: u32, ret: TypeId) -> u32 {
        let group = self.group(sub);
        if let Some(&idx) = self.children_ids.get(&(group, child_class, ret)) {
            return idx;
        }
        let idx = self.children.len() as u32;
        self.children_ids.insert((group, child_class, ret), idx);
        self.children.push(Children {
            layout: 0,
            ty: NONE,
        });
        if child_class != NO_CLASS {
            let layout = self.layout(group, child_class, ret);
            self.children[idx as usize] = Children { layout, ty: ret };
        }
        idx
    }
}

impl FieldLayout {
    /// The cell in the store class, `None` when nothing writes it
    #[inline(always)]
    pub fn cell(&self) -> Option<u16> {
        (self.cell_index != NO_FIELD).then_some(self.cell_index)
    }

    /// See the field
    #[inline(always)]
    pub fn duplicate_slot(&self) -> Option<u16> {
        (self.duplicate_slot != NO_DUP).then_some(self.duplicate_slot)
    }

    /// Whether its condition holds, `cond_ok` being the run's answer per condition
    #[inline(always)]
    pub fn holds(&self, cond_ok: &[bool]) -> bool {
        self.cond.is_none_or(|c| cond_ok[c.get() as usize])
    }

    /// Whether it's written for an object of type `ty`
    #[inline(always)]
    pub fn applies_to(&self, guards: &[Box<[TypeId]>], ty: TypeId) -> bool {
        self.type_guard
            .is_none_or(|g| guards[g.get() as usize].binary_search(&ty).is_ok())
    }

    /// Appends `,"key":`: a short key as one fixed-size copy of its window, cut back to its
    /// length
    #[inline(always)]
    pub fn write_key(&self, out: &mut Vec<u8>) {
        match &self.key {
            ResponseKey::Inline(window, len) => {
                let end = out.len() + *len as usize;
                out.extend_from_slice(window);
                out.truncate(end);
            }
            ResponseKey::Long(key) => out.extend_from_slice(key),
        }
    }

    /// `,"key":`
    #[inline(always)]
    pub fn quoted_key(&self) -> &[u8] {
        match &self.key {
            ResponseKey::Long(key) => key,
            ResponseKey::Inline(bytes, len) => &bytes[..*len as usize],
        }
    }

    /// The response key, read back from its `,"key":`
    pub fn response_key(&self) -> &str {
        let quoted = self.quoted_key();
        std::str::from_utf8(&quoted[2..quoted.len() - 2]).unwrap_or_default()
    }

    /// Level `level` is non-null: 0 the field, `list_depth` the items
    #[inline(always)]
    pub fn non_null(&self, level: u8) -> bool {
        self.non_null_mask & (1 << level) != 0
    }
}

fn key_window(key: &str) -> ResponseKey {
    let mut window = [0u8; KEY_WINDOW];
    let len = key.len() + 4;
    if len > KEY_WINDOW {
        let mut quoted = Vec::with_capacity(len);
        quoted.extend_from_slice(b",\"");
        quoted.extend_from_slice(key.as_bytes());
        quoted.extend_from_slice(b"\":");
        return ResponseKey::Long(quoted.into_boxed_slice());
    }
    window[..2].copy_from_slice(b",\"");
    window[2..len - 2].copy_from_slice(key.as_bytes());
    window[len - 2..len].copy_from_slice(b"\":");
    ResponseKey::Inline(window, len as u8)
}

#[test]
fn list_depth_and_item_nullability_are_independent() {
    // These used to collide: depth bit 0 and nullability bit 8 shared bit 24.
    let schema = crate::query_planner::planner::schema::load(
        "schema { query: Query }
         enum join__Graph { A @join__graph(name: \"a\", url: \"\") }
         type Query @join__type(graph: A) { x: [[[[[[[[Int!]]]]]]]] }
         type Other @join__type(graph: A) { x: [[[[[[[[[Int]]]]]]]]] }",
    )
    .unwrap();
    let field = schema.names.get("x").unwrap();
    let shape =
        |ty| field_shape_signature(&schema, schema.type_by_name(ty).unwrap(), field).unwrap();
    assert_ne!(shape("Query"), shape("Other"));
}
