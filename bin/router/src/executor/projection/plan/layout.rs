//! Client layouts: per (selection, store class, concrete type), the response keys in the order
//! the spec's field collection gives them, each with its store cell, its condition and what
//! kind of value it is. The writer (`projection/response.rs`) walks these, never the data.

use crate::executor::json_writer::quoted;
use crate::fast_exec::program::{Builder, NEVER, NO_CLASS, NO_FIELD};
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
    /// The field names of the entries whose response key is an alias, as (entry index, field
    /// name) sorted by entry index. A null error names the field, not the alias.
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

/// A field's definition on a type. Compared as a whole, so two definitions are equal only when
/// every part is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Shape {
    /// The same definition on every type
    Same,
    Typename,
    Field {
        ret: TypeId,
        name: u32,
        list_depth: u8,
        /// Bit `i`: level `i` is non-null, as `FieldLayout::non_null_mask`
        non_null: u16,
    },
}

/// The definition of field `name` on `t`, `None` when `t` has no such field
#[inline]
fn field_shape_signature(s: &Schema, t: TypeId, name: u32) -> Option<Shape> {
    if name == s.typename {
        return Some(Shape::Typename);
    }
    let f = &s.fields[s.field(t, name)? as usize];
    Some(Shape::Field {
        ret: f.ret,
        name,
        list_depth: f.flags >> LIST_SHIFT,
        non_null: f.non_null,
    })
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

/// The place of the first bit in `mask`. A mask always has one, because types only get a
/// group for the places they have.
fn first_place(mask: &[u64], key_places: &[KeyPlace]) -> usize {
    let b = set_bits(mask).next().expect("a type group has a place");
    key_places[b].place as usize
}

/// Where a field is written in a selection: one per field the walk meets, in document order.
/// Its index is its place.
#[derive(Clone, Copy)]
struct Occurrence {
    field: u32,
    /// The condition it's written under, 0 when it always is
    cond: u32,
    /// The object types it's written for (`Builder::guards`), 0 for every type
    types: u32,
}

/// A place of a response key, sorted by key and then by place.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct KeyPlace {
    key: u32,
    place: u32,
}

/// The field type of the layout being built, and its object types
#[derive(Clone, Copy)]
struct Position<'t> {
    ret: TypeId,
    types: &'t [TypeId],
}

/// The types a key's places apply to the same way. They share one entry.
struct TypeGroup {
    /// where its place mask starts in `LayoutBufs::words`
    at: u32,
    def: Shape,
    types: Vec<TypeId>,
}

/// Adds `t` to the group with places `mask` and definition `def`, a new one when none has them
fn add_to_group(
    groups: &mut Vec<TypeGroup>,
    words: &mut Vec<u64>,
    mask: &[u64],
    def: Shape,
    t: TypeId,
) {
    let mask_words = mask.len();
    match groups
        .iter_mut()
        .find(|g| g.def == def && words[g.at as usize..][..mask_words] == *mask)
    {
        Some(g) => g.types.push(t),
        None => {
            groups.push(TypeGroup {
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
    /// (selection set, condition) of the places of the key being emitted
    sub_selections: &'b mut Vec<(u32, u32)>,
    /// (entry, field name) of the aliased entries
    aliased: Vec<(u32, &'n str)>,
    /// How many duplicate slots the layout has handed out
    duplicate_slots_used: u16,
    /// the duplicate slot of the key being emitted, once one is needed
    current_key_slot: Option<u16>,
}

/// `layout`'s buffers, one set per nesting depth (a layout builds its children's layouts
/// in the middle of its own)
#[derive(Default)]
pub(crate) struct LayoutBufs {
    occurrences: Vec<Occurrence>,
    /// (fragment, condition, type set) of the spreads walked so far
    spreads: graphql_tools::lex::FxMap<(u32, u32, u32), ()>,
    /// The `@defer` fragments written right in the object
    anchors: Vec<DeferAnchor>,
    /// entries, and (place, entry) to put them in place order
    pending_entries: Vec<Option<FieldLayout>>,
    placed: Vec<(u32, u32)>,
    places: Vec<usize>,
    sub_selections: Vec<(u32, u32)>,
    by_key: Vec<KeyPlace>,
    groups: Vec<TypeGroup>,
    /// the groups' place masks, one bit per place of the key, 64 places a word
    words: Vec<u64>,
}

impl<'a, 's, 'o> Builder<'a, 's, 'o> {
    /// The id of a group of (selection set, condition) pairs, which has to be deduplicated
    /// already. Sets are compared as written, not by where they are, so a selection repeated
    /// in the document shares its layouts.
    pub(crate) fn group(&mut self, selections: &[(u32, u32)]) -> u32 {
        let selections: Vec<(u32, u32)> = selections
            .iter()
            .map(|&(set, cond)| (self.canon(set), cond))
            .collect();
        if let Some(&id) = self.scratch.groups.get(&selections) {
            return id;
        }
        let id = self.scratch.group_list.len() as u32;
        self.scratch.groups.insert(selections.clone(), id);
        self.scratch.group_list.push(selections);
        id
    }

    /// The first set with the same selections as `set`: same fields (with their whole
    /// sub-selections), fragments and conditions
    pub(crate) fn canon(&mut self, set: u32) -> u32 {
        // `@defer` fragments are told apart by where they're written
        if self.has_defer {
            return set;
        }
        let known = self.scratch.canon_sets[set as usize];
        if known != NONE {
            return known;
        }
        // the parser's content id: same fields, fragments and conditions as written
        let sig = self.op.set_sig[set as usize];
        let c = *self.scratch.canon_ids.entry(sig).or_insert(set);
        self.scratch.canon_sets[set as usize] = c;
        c
    }

    /// The type set the type condition `cond` leaves of `type_set`, `None` when it leaves
    /// nothing
    fn narrow(&mut self, type_set: u32, cond: Span, at: Position<'a>) -> Option<u32> {
        let t = self.cond_type(cond);
        if t == NONE {
            return None;
        }
        if let Some(&n) = self.scratch.narrowed.get(&(at.ret, type_set, t)) {
            return n;
        }
        let n = self.narrow_new(type_set, t, at);
        self.scratch.narrowed.insert((at.ret, type_set, t), n);
        n
    }

    fn narrow_new(&mut self, type_set: u32, t: TypeId, at: Position<'a>) -> Option<u32> {
        let base: &[TypeId] = if type_set == 0 {
            at.types
        } else {
            &self.guards[type_set as usize]
        };
        // Both are sorted, so walk the shorter and look each up in the longer. These are the
        // written types, so an interface-object interface that nothing implements still
        // keeps itself.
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
            return Some(type_set);
        }
        if kept.is_empty() {
            return None;
        }
        Some(self.guard(kept))
    }

    fn guard(&mut self, types: Box<[TypeId]>) -> u32 {
        if let Some(&id) = self.scratch.guard_ids.get(&types) {
            return id;
        }
        let id = self.guards.len() as u32;
        self.guards.push(types.clone());
        self.scratch.guard_ids.insert(types, id);
        id
    }

    /// Adds the fields of `set` to `bufs.occurrences` in document order, and its `@defer`
    /// fragments to `bufs.anchors`. A fragment spread again under the same condition and types
    /// adds nothing new (its fields are all in place already, first), so it's walked once:
    /// `bufs.spreads` has the ones walked. Without that, fragments that spread the next one
    /// twice grow the walk 2^depth.
    fn collect(
        &mut self,
        set: u32,
        cond: u32,
        type_set: u32,
        at: Position<'a>,
        bufs: &mut LayoutBufs,
    ) {
        let op = self.op;
        for &sel in op.set(set) {
            match sel {
                Sel::Field(field) => {
                    let own = self.dirs(op.fields[field as usize].dirs);
                    let cond = self.and(cond, own);
                    if cond != NEVER {
                        bufs.occurrences.push(Occurrence {
                            field,
                            cond,
                            types: type_set,
                        });
                    }
                }
                Sel::Inline(i) => {
                    let inline = &op.inlines[i as usize];
                    let types = match inline.cond {
                        Some(type_cond) => match self.narrow(type_set, type_cond, at) {
                            Some(types) => types,
                            None => continue,
                        },
                        None => type_set,
                    };
                    let own = self.dirs(inline.dirs);
                    let mut cond = self.and(cond, own);
                    if cond == NEVER {
                        continue;
                    }
                    if self.has_defer {
                        cond = self.defer_block(
                            FragRef::Inline(i),
                            inline.dirs,
                            cond,
                            types,
                            &mut bufs.anchors,
                        );
                    }
                    self.collect(inline.set, cond, types, at, bufs);
                }
                Sel::Spread(i) => {
                    let spread = &op.spreads[i as usize];
                    let frag = &op.frags[spread.frag as usize];
                    let Some(types) = self.narrow(type_set, frag.cond, at) else {
                        continue;
                    };
                    let own = self.dirs(spread.dirs);
                    let mut cond = self.and(cond, own);
                    if cond == NEVER {
                        continue;
                    }
                    if self.has_defer {
                        // each `@defer` spread is a block of its own: walk them all
                        cond = self.defer_block(
                            FragRef::Spread(i),
                            spread.dirs,
                            cond,
                            types,
                            &mut bufs.anchors,
                        );
                    } else if bufs
                        .spreads
                        .insert((spread.frag, cond, types), ())
                        .is_some()
                    {
                        continue;
                    }
                    self.collect(frag.set, cond, types, at, bufs);
                }
            }
        }
    }

    fn cond_type(&mut self, cond: Span) -> TypeId {
        if let Some(&t) = self.scratch.cond_types.get(&cond.0) {
            return t;
        }
        let t = self.s.type_by_name(self.op.text(cond)).unwrap_or(NONE);
        self.scratch.cond_types.insert(cond.0, t);
        t
    }

    /// The client layout of `group` read from objects of `class` at a field of type `ret`: one
    /// for every concrete type there. Entries that only some types get are kept to them.
    pub(crate) fn layout(&mut self, group: u32, class: u32, ret: TypeId) -> u32 {
        if let Some(&id) = self.scratch.layout_ids.get(&(group, class, ret)) {
            return id;
        }
        let op = self.op;
        let at = Position {
            ret,
            types: self.s.written_types(ret),
        };
        let mut buffers = self.scratch.layout_bufs.pop().unwrap_or_default();
        buffers.occurrences.clear();
        buffers.spreads.clear();
        for i in 0..self.scratch.group_list[group as usize].len() {
            let (set, cond) = self.scratch.group_list[group as usize][i];
            self.collect(set, cond, 0, at, &mut buffers);
        }
        let LayoutBufs {
            occurrences,
            anchors,
            pending_entries,
            placed,
            places,
            sub_selections,
            by_key,
            groups,
            words,
            ..
        } = &mut *buffers;
        let anchors = std::mem::take(anchors).into_boxed_slice();
        let id = self.layouts.len() as u32;
        self.scratch.layout_ids.insert((group, class, ret), id);
        self.layouts.push(ObjectLayout {
            fixed: false,
            entries: Box::new([]),
            duplicate_slot_count: 0,
            anchors,
            aliased: Box::new([]),
        });
        pending_entries.clear();
        placed.clear();
        // Each key once, with all its places in document order. Entries are put back in place
        // order at the end, so the order of the keys here doesn't matter. An abstract type
        // that nothing implements has no objects, so there's nothing to write.
        by_key.clear();
        if !at.types.is_empty() {
            by_key.extend(occurrences.iter().enumerate().map(|(i, o)| KeyPlace {
                key: op.fields[o.field as usize].key,
                place: i as u32,
            }));
            by_key.sort_unstable();
        }
        let mut out = Emit {
            pending_entries,
            placed,
            sub_selections,
            aliased: Vec::new(),
            duplicate_slots_used: 0,
            current_key_slot: None,
        };
        for key_places in by_key.chunk_by(|a, b| a.key == b.key) {
            let k = key_places[0].key;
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
            out.current_key_slot = None;
            let same_def = self.same_def(key_places, occurrences, at);
            let guarded = key_places
                .iter()
                .any(|kp| occurrences[kp.place as usize].types != 0);
            // The short ways, one entry for the whole key: no guards on a definition every type
            // agrees on, or a single guard that names exactly where to write it.
            let direct = if !guarded && same_def {
                Some((0, at.types[0]))
            } else if guarded && key_places.len() == 1 {
                let guard = occurrences[key_places[0].place as usize].types;
                let types = &self.guards[guard as usize];
                (same_def || types.len() == 1).then(|| (guard, types[0]))
            } else {
                None
            };
            places.clear();
            if let Some((guard, representative)) = direct {
                places.extend(key_places.iter().map(|kp| kp.place as usize));
                self.emit(
                    &mut out,
                    occurrences,
                    &key,
                    places,
                    guard,
                    representative,
                    at,
                );
                continue;
            }
            groups.clear();
            words.clear();
            self.group_types(key_places, occurrences, same_def, at, groups, words);
            let mask_words = key_places.len().div_ceil(64);
            for group in groups.drain(..) {
                places.clear();
                let mask = &words[group.at as usize..][..mask_words];
                places.extend(set_bits(mask).map(|b| key_places[b].place as usize));
                let (guard, representative) = self.group_guard(group.types, at);
                self.emit(
                    &mut out,
                    occurrences,
                    &key,
                    places,
                    guard,
                    representative,
                    at,
                );
            }
        }
        let Emit {
            pending_entries,
            placed,
            aliased,
            duplicate_slots_used,
            ..
        } = out;
        placed.sort_unstable();
        // entries move to place order: their aliases go with them
        let aliased: Box<[(u16, Box<str>)]> = placed
            .iter()
            .enumerate()
            .filter_map(|(new_index, &(_, entry))| {
                // pushed as the entries were: sorted by entry
                let a = aliased.binary_search_by_key(&entry, |a| a.0).ok()?;
                Some((new_index as u16, aliased[a].1.into()))
            })
            .collect();
        let entries: Box<[FieldLayout]> = placed
            .iter()
            .map(|&(_, entry)| {
                pending_entries[entry as usize]
                    .take()
                    .expect("each entry is placed once")
            })
            .collect();
        let layout = &mut self.layouts[id as usize];
        layout.fixed = entries.iter().all(|e| e.direct != Direct::General);
        layout.aliased = aliased;
        layout.entries = entries;
        layout.duplicate_slot_count = duplicate_slots_used;
        self.scratch.layout_bufs.push(buffers);
        id
    }

    /// Whether every place of a key has the same definition on every type. One key may be
    /// different fields on different types (`... on A { v: a } ... on B { v: b }`); one name
    /// is the same definition when the field is the type's own (an object type), or the schema
    /// says every implementation agrees.
    fn same_def(&self, key_places: &[KeyPlace], occurrences: &[Occurrence], at: Position) -> bool {
        let name_at = |kp: &KeyPlace| {
            let field = occurrences[kp.place as usize].field;
            self.op.fields[field as usize].name
        };
        let name = name_at(&key_places[0]);
        key_places.iter().all(|kp| name_at(kp) == name)
            && (name == self.s.typename
                || at.types.len() == 1
                || self
                    .s
                    .field(at.ret, name)
                    .is_some_and(|f| self.s.fields[f as usize].flags & F_SAME != 0))
    }

    /// The definition of the key's field on `t` at the first place of `mask`, `None` when `t`
    /// has no such field
    fn group_shape(
        &self,
        same_def: bool,
        mask: &[u64],
        key_places: &[KeyPlace],
        occurrences: &[Occurrence],
        t: TypeId,
    ) -> Option<Shape> {
        if same_def {
            return Some(Shape::Same);
        }
        let field = occurrences[first_place(mask, key_places)].field;
        field_shape_signature(self.s, t, self.op.fields[field as usize].name)
    }

    /// Splits the types into `groups`: the types that get the same places of a key, with the
    /// same definition. Place masks are `key_places.len().div_ceil(64)` words, a bit per place.
    fn group_types(
        &mut self,
        key_places: &[KeyPlace],
        occurrences: &[Occurrence],
        same_def: bool,
        at: Position,
        groups: &mut Vec<TypeGroup>,
        words: &mut Vec<u64>,
    ) {
        let op = self.op;
        let type_count = at.types.len();
        let mask_words = key_places.len().div_ceil(64);
        let bit_at = |b: usize| (b / 64, 1u64 << (b % 64));
        // One mask of `mask_words` words per type: every type gets the unguarded places, and
        // the guarded ones only go to their types. The last mask is for an object only known
        // as the interface, which gets the unguarded places only.
        let mut type_masks = std::mem::take(&mut self.scratch.type_masks);
        type_masks.clear();
        type_masks.resize(mask_words, 0);
        for (b, kp) in key_places.iter().enumerate() {
            if occurrences[kp.place as usize].types == 0 {
                let (word, bit) = bit_at(b);
                type_masks[word] |= bit;
            }
        }
        let has_unguarded_place = type_masks.iter().any(|&v| v != 0);
        type_masks.reserve(type_count * mask_words);
        for _ in 0..type_count {
            type_masks.extend_from_within(0..mask_words);
        }
        // The types a guarded place names. Without unguarded places, they're the only ones
        // that get any.
        let mut types_with_places = std::mem::take(&mut self.scratch.types_with_places);
        types_with_places.clear();
        for (b, kp) in key_places.iter().enumerate() {
            let type_set = occurrences[kp.place as usize].types;
            if type_set == 0 {
                continue;
            }
            let (word, bit) = bit_at(b);
            for &t in self.guards[type_set as usize].iter() {
                if let Ok(type_index) = at.types.binary_search(&t) {
                    let mask = &mut type_masks[type_index * mask_words..][..mask_words];
                    if mask.iter().all(|&v| v == 0) {
                        types_with_places.push(type_index as u32);
                    }
                    mask[word] |= bit;
                }
            }
        }
        // A leaf is only written up to its first place that always holds, later places change
        // nothing: dropping them lets the types that write the same entries share one group.
        // This only runs for keys with more than 64 places. For smaller keys it would merge
        // groups into one that covers every object type, and such a group loses its guard
        // (see `group_guard`).
        let leaf = mask_words > 1
            && key_places.iter().all(|kp| {
                let field = occurrences[kp.place as usize].field;
                op.set(op.fields[field as usize].set).is_empty()
            });
        if leaf {
            for mask in type_masks.chunks_exact_mut(mask_words) {
                let unconditional =
                    set_bits(mask).find(|&b| occurrences[key_places[b].place as usize].cond == 0);
                if let Some(b) = unconditional {
                    clear_after(mask, b);
                }
            }
        }
        if has_unguarded_place {
            types_with_places.clear();
            types_with_places.extend(0..type_count as u32);
        } else {
            types_with_places.sort_unstable();
        }
        for &type_index in types_with_places.iter() {
            let mask = &type_masks[type_index as usize * mask_words..][..mask_words];
            let t = at.types[type_index as usize];
            if let Some(def) = self.group_shape(same_def, mask, key_places, occurrences, t) {
                add_to_group(groups, words, mask, def, t);
            }
        }
        // an object only known as the interface (an interface object subgraph names it, or no
        // `__typename` came back) gets the unguarded places, with the interface's own
        // definition
        if has_unguarded_place && at.types.binary_search(&at.ret).is_err() {
            let mask = &type_masks[type_count * mask_words..][..mask_words];
            if let Some(def) = self.group_shape(same_def, mask, key_places, occurrences, at.ret) {
                add_to_group(groups, words, mask, def, at.ret);
            }
        }
        self.scratch.type_masks = type_masks;
        self.scratch.types_with_places = types_with_places;
    }

    /// The type guard of a group and the type its entry is made for. A group of every object
    /// type needs no guard; the interface itself isn't one of them.
    fn group_guard(&mut self, mut types: Vec<TypeId>, at: Position) -> (u32, TypeId) {
        // objects come first, so `types[0]` is one whenever there is one
        let representative = types[0];
        if types.iter().filter(|&&t| t != at.ret).count() == at.types.len() {
            (0, at.types[0])
        } else {
            types.sort_unstable();
            (self.guard(types.into_boxed_slice()), representative)
        }
    }

    /// Makes the entry of `key` for `representative` and puts it at each of `places`, in
    /// document order: the key is written at its first place that holds
    #[allow(clippy::too_many_arguments)]
    fn emit(
        &mut self,
        out: &mut Emit<'_, 's>,
        occurrences: &[Occurrence],
        key: &LayoutKey,
        places: &[usize],
        type_guard: u32,
        representative: TypeId,
        at: Position,
    ) {
        let op = self.op;
        let first = occurrences[places[0]].field;
        let f = &op.fields[first as usize];
        // the sub-selections of every place, each under its own condition
        out.sub_selections.clear();
        out.sub_selections.extend(
            places
                .iter()
                .map(|&i| {
                    (
                        op.fields[occurrences[i].field as usize].set,
                        occurrences[i].cond,
                    )
                })
                .filter(|&(set, _)| !op.set(set).is_empty()),
        );
        out.sub_selections.dedup();
        // a key whose first place may not hold is written at each place until one that always
        // does, at the first that holds
        let written = places
            .iter()
            .position(|&i| occurrences[i].cond == 0)
            .map_or(places.len(), |p| p + 1);
        let duplicate_slot = if written > 1 {
            *out.current_key_slot.get_or_insert_with(|| {
                out.duplicate_slots_used += 1;
                out.duplicate_slots_used - 1
            })
        } else {
            NO_DUP
        };
        // the root's introspection: one value the router puts in the root object
        let intro =
            at.ret == self.root_ty() && crate::fast_exec::program::is_introspection(op, first);
        let Some(template) = self.entry(representative, f.name, key, out.sub_selections, intro)
        else {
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
        for &i in &places[..written] {
            if let Some(a) = alias {
                out.aliased.push((out.pending_entries.len() as u32, a));
            }
            let mut e = template.clone();
            e.cond = NonZeroU32::new(occurrences[i].cond);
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
    fn entry(
        &mut self,
        ty: TypeId,
        name: u32,
        key: &LayoutKey,
        sub_selections: &[(u32, u32)],
        intro: bool,
    ) -> Option<FieldLayout> {
        let s = self.s;
        let base = FieldLayout {
            key: key_window(key.name),
            direct: Direct::General,
            kind: EntryKind::Typename,
            list_depth: 0,
            non_null_mask: 1,
            cell_index: key.cell,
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
        let field_def = &s.fields[s.field(ty, name)? as usize];
        let ret = field_def.ret;
        let kind = match s.ty(ret).kind {
            Kind::Object | Kind::Interface | Kind::Union => {
                EntryKind::Object(self.children_of(sub_selections, key.child_class, ret))
            }
            Kind::Other => match s.enums.get(&ret) {
                Some(values) => EntryKind::Enum(match self.scratch.enum_ids.get(&ret) {
                    Some(&i) => i,
                    None => {
                        let i = self.enums.len() as u32;
                        self.enums.push(values.iter().map(|v| quoted(v)).collect());
                        self.scratch.enum_ids.insert(ret, i);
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
            list_depth: field_def.flags >> LIST_SHIFT,
            non_null_mask: field_def.non_null,
            ..base
        })
    }

    /// The `Children` index of the objects of type `ret` read from `child_class` with the
    /// selections `sub_selections`; builds their layout the first time
    fn children_of(&mut self, sub_selections: &[(u32, u32)], child_class: u32, ret: TypeId) -> u32 {
        let group = self.group(sub_selections);
        if let Some(&idx) = self.scratch.children_ids.get(&(group, child_class, ret)) {
            return idx;
        }
        let idx = self.children.len() as u32;
        self.scratch
            .children_ids
            .insert((group, child_class, ret), idx);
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
        std::str::from_utf8(&quoted[2..quoted.len() - 2]).expect("a key is made from a str")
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
