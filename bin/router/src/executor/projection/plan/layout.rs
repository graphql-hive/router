//! Client layouts: per (selection, store class, concrete type), the response keys in the order
//! the spec's field collection gives them, each with its store cell, its condition and what
//! kind of value it is. The writer (`projection/response.rs`) walks these, never the data.

use crate::fast_exec::program::{quoted, Builder, NEVER, NO_CLASS, NO_FIELD, SPREAD};
use crate::query_planner::planner::op::{Sel, Span};
use crate::query_planner::planner::schema::{Kind, Schema, TypeId, NONE};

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
    /// The condition the fragment sits under, its own block left out
    pub cond: u32,
    /// The object types it applies to (`ExecutionProgram::guards`), 0 every type
    pub types: u32,
}

pub const NO_DUP: u16 = u16::MAX;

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
    /// The cell in the store class, `NO_FIELD` when nothing writes it
    pub cell_index: u16,
    /// Condition id, 0 always
    pub cond: u32,
    /// The object types it's written for (`ExecutionProgram::guards`), 0 every type
    pub type_guard: u32,
    /// A key written at its first place that holds: the slot that says it's written
    pub duplicate_slot: u16,
}

// the writer walks entries one after another: keep each within a cache line
const _: () = assert!(std::mem::size_of::<FieldLayout>() <= 64);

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

/// One part of a key's places: (places mask, field definition, its types)
/// A field's definition on `t`: name, and return type mixed with list shape and nullability.
/// `None` when `t` has no such field
#[inline]
fn field_shape_signature(s: &Schema, t: TypeId, nm: u32) -> Option<(u32, u32)> {
    if nm == s.typename {
        return Some((nm, NONE));
    }
    let f = &s.fields[s.field(t, nm)? as usize];
    Some((
        nm,
        f.ret
            ^ ((f.flags >> crate::query_planner::planner::schema::LIST_SHIFT) as u32) << 24
            ^ (f.non_null as u32) << 16,
    ))
}

/// The first place in `mask` whose condition always holds
fn first_always(mask: &[u64], kg: &[(u32, u32)], occ: &[(u32, u32, u32)]) -> Option<usize> {
    for (wi, &word) in mask.iter().enumerate() {
        let mut bits = word;
        while bits != 0 {
            let b = wi * 64 + bits.trailing_zeros() as usize;
            if occ[kg[b].1 as usize].1 == 0 {
                return Some(b);
            }
            bits &= bits - 1;
        }
    }
    None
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

/// The occurrence of the first place in `mask`, which has one
fn first_place(mask: &[u64], kg: &[(u32, u32)]) -> usize {
    let at = mask.iter().position(|&v| v != 0).unwrap_or(0);
    kg[at * 64 + mask[at].trailing_zeros() as usize].1 as usize
}

/// The types a key's places apply to the same way: one entry each
struct Part {
    /// where its place mask starts in `LayoutBufs::words`
    at: u32,
    /// the field definition, when places differ by it
    def: Option<(u32, u32)>,
    types: Vec<TypeId>,
}

/// Adds `t` to the part with places `mask` and definition `def`, a new one when none has them
fn add_part(
    parts: &mut Vec<Part>,
    words: &mut Vec<u64>,
    mask: &[u64],
    def: Option<(u32, u32)>,
    t: TypeId,
) {
    let w = mask.len();
    let found = parts
        .iter_mut()
        .find(|p| p.def == def && words[p.at as usize..p.at as usize + w] == *mask);
    match found {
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

/// `layout`'s buffers, one set per nesting depth (a layout builds its children's layouts
/// in the middle of its own)
#[derive(Default)]
pub(crate) struct LayoutBufs {
    /// (field, condition, type set) per place
    occ: Vec<(u32, u32, u32)>,
    /// (fragment, condition, type set) of the spreads walked so far
    spreads: graphql_tools::lex::FxMap<(u32, u32, u32), ()>,
    /// entries, and (place, entry) to put them in place order
    ents: Vec<Option<FieldLayout>>,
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
                        c = self.defer_block(i, inl.dirs, c, ts);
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
                        c = self.defer_block(sp | SPREAD, dirs, c, ts);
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
        let s = self.s;
        let types = s.written_types(ret);
        let saved_types = std::mem::replace(&mut self.pos_types, types);
        let saved_ret = std::mem::replace(&mut self.pos_ret, ret);
        let mut lb = self.layout_bufs.pop().unwrap_or_default();
        let LayoutBufs {
            occ,
            spreads,
            ents,
            placed,
            places,
            sub,
            by_key,
            parts,
            words,
        } = &mut *lb;
        occ.clear();
        spreads.clear();
        for i in 0..self.group_list[group as usize].len() {
            let (set, cond) = self.group_list[group as usize][i];
            self.collect(set, cond, 0, occ, spreads);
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
        ents.clear();
        placed.clear();
        let mut aliased: Vec<(u32, &str)> = Vec::new();
        // each key once, with all its places in document order: (key, place) sorted. Entries
        // are put back in place order at the end, so the keys' order here doesn't matter.
        by_key.clear();
        by_key.extend(
            occ.iter()
                .enumerate()
                .map(|(i, o)| (op.fields[o.0 as usize].key, i as u32)),
        );
        by_key.sort_unstable();
        // an abstract type nothing implements: no object can show up, so nothing to write
        if self.pos_types.is_empty() {
            by_key.clear();
        }
        // `ret` isn't one of the types: an abstract type, its objects may come back as the
        // type itself
        let iface = self.pos_types.binary_search(&ret).is_err();
        let mut dups = 0u16;
        let mut g = 0;
        // per key: groups of types that get the same places and the same field definition
        while g < by_key.len() {
            let k = by_key[g].0;
            let end = g + by_key[g..].iter().take_while(|e| e.0 == k).count();
            let kg = &by_key[g..end];
            g = end;
            let name = op.keys.name(k);
            let fname = op.fields[occ[kg[0].1 as usize].0 as usize].name;
            let sc = self.field_of(class, k);
            let child_class = if sc == NO_FIELD {
                NO_CLASS
            } else {
                self.classes_out[class as usize].keys[sc as usize].child
            };
            parts.clear();
            words.clear();
            // place masks are `w` words long
            let w = kg.len().div_ceil(64);
            let guarded = kg.iter().any(|e| occ[e.1 as usize].2 != 0);
            // one key may be different fields on different types (`... on A { v: a } ... on B
            // { v: b }`)
            let one_name = kg
                .iter()
                .all(|e| op.fields[occ[e.1 as usize].0 as usize].name == fname);
            // same definition on every type: the field is the type's own (an object type),
            // or the schema says every implementation agrees
            let same_def = one_name
                && (fname == s.typename
                    || self.pos_types.len() == 1
                    || s.field(ret, fname).is_some_and(|f| {
                        s.fields[f as usize].flags & crate::query_planner::planner::schema::F_SAME
                            != 0
                    }));
            // A single type guard already identifies the exact set on which to
            // write a unique field, provided its definition is unambiguous.
            let direct = if !guarded && same_def {
                Some((0, self.pos_types[0]))
            } else if guarded && kg.len() == 1 {
                let guard = occ[kg[0].1 as usize].2;
                let types = &self.guards[guard as usize];
                (same_def || types.len() == 1).then(|| (guard, types[0]))
            } else {
                None
            };
            if direct.is_none() {
                // places per type, a row of `w` words each, 64 places a word: every type gets
                // the unguarded ones, the guarded ones only their types. Row `n`: an object
                // only known as the interface, unguarded places only
                let n = self.pos_types.len();
                let mut masks = std::mem::take(&mut self.masks);
                masks.clear();
                masks.resize(w, 0);
                for (b, e) in kg.iter().enumerate() {
                    if occ[e.1 as usize].2 == 0 {
                        masks[b / 64] |= 1 << (b % 64);
                    }
                }
                let any_all = masks.iter().any(|&v| v != 0);
                if w == 1 {
                    masks.resize(n + 1, masks[0]);
                } else {
                    for _ in 0..n {
                        masks.extend_from_within(0..w);
                    }
                }
                // the types a guarded place names; without unguarded places, the only ones
                // that get any
                let mut named = std::mem::take(&mut self.named);
                named.clear();
                for (b, e) in kg.iter().enumerate() {
                    let ts = occ[e.1 as usize].2;
                    if ts == 0 {
                        continue;
                    }
                    for &t in self.guards[ts as usize].iter() {
                        if let Ok(x) = self.pos_types.binary_search(&t) {
                            let m = &mut masks[x * w..x * w + w];
                            if m.iter().all(|&v| v == 0) {
                                named.push(x as u32);
                            }
                            m[b / 64] |= 1 << (b % 64);
                        }
                    }
                }
                // a leaf is only written up to its first place that always holds, later places
                // change nothing: dropping them lets the types that write the same entries
                // share one part. Only for keys of more than 64 places: the others' layouts stay
                // as they were (a part merged to every object type loses its guard, see below)
                let leaf = w > 1
                    && kg.iter().all(|e| {
                        op.set(op.fields[occ[e.1 as usize].0 as usize].set)
                            .is_empty()
                    });
                if leaf {
                    for x in 0..=n {
                        let m = &mut masks[x * w..x * w + w];
                        if let Some(b) = first_always(m, kg, occ) {
                            clear_after(m, b);
                        }
                    }
                }
                if !any_all {
                    named.sort_unstable();
                } else {
                    named.clear();
                    named.extend(0..n as u32);
                }
                for &x in named.iter() {
                    let x = x as usize;
                    let mask = &masks[x * w..x * w + w];
                    let t = self.pos_types[x];
                    let dsig = if same_def {
                        None
                    } else {
                        // same definition = same name, return type, list shape and nullability
                        let name = op.fields[occ[first_place(mask, kg)].0 as usize].name;
                        let Some(d) = field_shape_signature(s, t, name) else {
                            continue;
                        };
                        Some(d)
                    };
                    add_part(parts, words, mask, dsig, t);
                }
                // an object only known as the interface (an interface object subgraph names
                // it, or no `__typename` came back) gets the unguarded places, with the
                // interface's own definition
                if any_all && iface {
                    let mask = &masks[n * w..n * w + w];
                    let dsig = if same_def {
                        None
                    } else {
                        let name = op.fields[occ[first_place(mask, kg)].0 as usize].name;
                        field_shape_signature(s, ret, name)
                    };
                    if same_def || dsig.is_some() {
                        add_part(parts, words, mask, dsig, ret);
                    }
                }
                self.masks = masks;
                self.named = named;
            }
            let mut key_dup = NO_DUP;
            enum Placement {
                All(u32, TypeId),
                Selected(Part),
            }
            let all = direct.map(|(guard, ty)| Placement::All(guard, ty));
            for part in all
                .into_iter()
                .chain(parts.drain(..).map(Placement::Selected))
            {
                places.clear();
                let (guard, rep) = match part {
                    Placement::All(guard, ty) => {
                        places.extend(kg.iter().map(|&(_, i)| i as usize));
                        (guard, ty)
                    }
                    Placement::Selected(Part { at, mut types, .. }) => {
                        let mask = &words[at as usize..at as usize + w];
                        for (wi, &word) in mask.iter().enumerate() {
                            let mut bits = word;
                            while bits != 0 {
                                let b = wi * 64 + bits.trailing_zeros() as usize;
                                places.push(kg[b].1 as usize);
                                bits &= bits - 1;
                            }
                        }
                        // Objects come first. The interface itself doesn't count toward every type.
                        let rep = types[0];
                        if types.iter().filter(|&&t| t != ret).count() == self.pos_types.len() {
                            (0, self.pos_types[0])
                        } else {
                            types.sort_unstable();
                            (self.guard(types.into_boxed_slice()), rep)
                        }
                    }
                };
                let f = &op.fields[occ[places[0]].0 as usize];
                // the sub-selections of every place, each under its own condition
                sub.clear();
                sub.extend(
                    places
                        .iter()
                        .map(|&i| (op.fields[occ[i].0 as usize].set, occ[i].1))
                        .filter(|&(set, _)| !op.set(set).is_empty()),
                );
                sub.dedup();
                // a key whose first place may not hold is written at each place until one that
                // always does, at the first that holds
                let written = places
                    .iter()
                    .position(|&i| occ[i].1 == 0)
                    .map_or(usize::MAX, |p| p + 1);
                let dup = if written > 1 && places.len() > 1 {
                    if key_dup == NO_DUP {
                        dups += 1;
                        key_dup = dups - 1;
                    }
                    key_dup
                } else {
                    NO_DUP
                };
                // the root's introspection: one value the router puts in the root object
                let intro = ret == self.root_ty()
                    && crate::fast_exec::program::is_introspection(op, occ[places[0]].0);
                let Some(template) = self.entry(rep, f.name, name, sc, child_class, sub, intro)
                else {
                    continue;
                };
                // the root's introspection fields have no name in the schema
                let alias = s
                    .names
                    .names
                    .get(f.name as usize)
                    .copied()
                    .filter(|&n| n != name);
                let entries = std::iter::repeat_n(template, written.min(places.len()));
                for (&i, mut e) in places.iter().zip(entries) {
                    if let Some(a) = alias {
                        aliased.push((ents.len() as u32, a));
                    }
                    e.cond = occ[i].1;
                    e.type_guard = guard;
                    e.duplicate_slot = dup;
                    e.direct = self.direct_write(&e);
                    placed.push((i as u32, ents.len() as u32));
                    ents.push(Some(e));
                }
            }
        }
        placed.sort_unstable();
        // entries move to place order: their aliases go with them
        let aliased: Box<[(u16, Box<str>)]> = if aliased.is_empty() {
            Box::default()
        } else {
            placed
                .iter()
                .enumerate()
                .filter_map(|(at, &(_, x))| {
                    // pushed as the entries were: sorted by entry
                    let a = aliased.binary_search_by_key(&x, |a| a.0).ok()?;
                    Some((at as u16, aliased[a].1.into()))
                })
                .collect()
        };
        let entries: Box<[FieldLayout]> = placed
            .iter()
            .map(|&(_, x)| ents[x as usize].take().unwrap())
            .collect();
        let l = &mut self.layouts[id as usize];
        l.fixed = entries.iter().all(|e| e.direct != Direct::General);
        l.aliased = aliased;
        l.entries = entries;
        l.duplicate_slot_count = dups;
        self.layout_bufs.push(lb);
        self.pos_types = saved_types;
        self.pos_ret = saved_ret;
        id
    }

    /// See `Direct`. Children's layouts are built before their parent's entries are placed.
    fn direct_write(&self, e: &FieldLayout) -> Direct {
        if e.cell_index == NO_FIELD
            || e.cond != 0
            || e.type_guard != 0
            || e.duplicate_slot != NO_DUP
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
            cond: 0,
            type_guard: 0,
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
        let depth = fd.flags >> crate::query_planner::planner::schema::LIST_SHIFT;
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
