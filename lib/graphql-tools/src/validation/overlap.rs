// OverlappingFieldsCanBeMerged, step for step what graphql-tools does (it follows graphql-js),
// so the conflicts and their order come out the same, quirks included (see `find_conflict`).

use super::doc::{Range, Sel, Ty};
use super::fmt::same_value;
use super::schema::{FieldDef, Kind, Schema, TypeDef};
use super::validate::Validator;
use crate::lex::FxMap;
use std::collections::HashSet;
use std::hash::BuildHasherDefault;
use std::rc::Rc;

#[cfg(test)]
thread_local! {
    /// tests turn the quick check off to compare against the pairwise walk alone
    pub(crate) static PAIRWISE_ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// how many sets the quick check cleared on its own
    pub(crate) static QUICK_CLEARED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Default)]
pub struct Overlap<'x, 'a> {
    /// (a, b) -> mutually exclusive, both ways
    compared: FxMap<(&'a str, &'a str), bool>,
    /// fields and spreads of a selection set seen from a parent type, they never change during
    /// a walk and the same sets get compared over and over
    collected: FxMap<SetKey, Rc<Collected<'a, 'x>>>,
    /// selection sets (by parent type) the quick check went through without a conflict,
    /// nested ones included: nothing left to compare in them
    cleared: HashSet<SetKey, BuildHasherDefault<crate::lex::FxHasher>>,
    /// Sets the quick check went through for their response shape only, nested ones included.
    /// Their field names and arguments are still to be checked.
    shaped: HashSet<SetKey, BuildHasherDefault<crate::lex::FxHasher>>,
}

struct Collected<'a, 'x> {
    fields: FieldMap<'a, 'x>,
    /// The fragments spread in the set, each once
    fragment_names: Vec<&'a str>,
}

enum Reason {
    Message(String),
    Nested(Vec<(String, Reason)>),
}

struct Conflict {
    name: String,
    reason: Reason,
    left: Vec<u32>,
    right: Vec<u32>,
}

/// A selection set seen from a parent type, the type packed like `Entry::parent`
type SetKey = (u32, Range);

fn set_key(parent: Option<u32>, r: Range) -> SetKey {
    (pack(parent), r)
}

/// A type id in a `u32`, `u32::MAX` for an unknown type. Entries and set keys are kept by the
/// thousand, and an `Option<u32>` would grow an entry by half, so they store this instead.
/// `Entry::parent` is the only place that reads it back.
fn pack(type_id: Option<u32>) -> u32 {
    type_id.unwrap_or(u32::MAX)
}

/// A field and the type it's selected on
#[derive(Clone, Copy)]
struct Entry<'x> {
    parent: u32,
    field: u32,
    def: Option<&'x FieldDef<'x>>,
}

impl<'x> Entry<'x> {
    fn new(parent: Option<u32>, field: u32, def: Option<&'x FieldDef<'x>>) -> Self {
        Entry {
            parent: pack(parent),
            field,
            def,
        }
    }

    fn parent(&self) -> Option<u32> {
        (self.parent != u32::MAX).then_some(self.parent)
    }
}

/// response name -> fields, in the order names were first seen
#[derive(Default)]
struct FieldMap<'a, 'x> {
    ids: FxMap<&'a str, usize>,
    list: Vec<(&'a str, Vec<Entry<'x>>)>,
}

impl<'a, 'x> FieldMap<'a, 'x> {
    fn get(&self, name: &str) -> Option<&[Entry<'x>]> {
        self.ids.get(name).map(|&i| self.list[i].1.as_slice())
    }
}

impl<'x, 'a> Overlap<'x, 'a> {
    pub fn within(&mut self, v: &mut Validator<'x, 'a>, parent: Option<u32>, r: Range) {
        // documents with spreads always take the walk below, skip the lookups
        let quick = v.doc.spreads.is_empty();
        if quick && (self.cleared.contains(&set_key(parent, r)) || self.quick(v, parent, r)) {
            return;
        }
        let mut visited = Vec::new();
        let conflicts = {
            let v: &Validator<'x, 'a> = v;
            let collected = self.fields(v, parent, r);
            let Collected {
                fields: map,
                fragment_names: names,
            } = &*collected;
            let mut out = Vec::new();
            // conflicts among the fields of the set itself
            for (name, fields) in &map.list {
                for (i, a) in fields.iter().enumerate() {
                    for b in &fields[i + 1..] {
                        if let Some(c) = self.find_conflict(v, name, a, b, false, &mut visited) {
                            out.push(c);
                        }
                    }
                }
            }
            // then between those fields and each fragment spread here, and between every two
            // of those fragments
            for (i, f1) in names.iter().enumerate() {
                self.fields_and_fragment(v, &mut out, map, f1, false, &mut visited);
                for f2 in &names[i + 1..] {
                    self.between_fragments(v, &mut out, f1, f2, false, &mut visited);
                }
            }
            out
        };
        for c in conflicts {
            let mut locs = c.left;
            locs.extend(c.right);
            let msg = format!(
                "Fields \"{}\" conflict because {}. Use different aliases on the fields to fetch both if this was intentional.",
                c.name,
                reason(&c.reason)
            );
            v.err("OverlappingFieldsCanBeMerged", msg, locs);
        }
    }

    fn find_conflict(
        &mut self,
        v: &Validator<'x, 'a>,
        name: &str,
        e1: &Entry<'x>,
        e2: &Entry<'x>,
        parents_exclusive: bool,
        visited: &mut Vec<&'a str>,
    ) -> Option<Conflict> {
        let doc = v.doc;
        let (f1, f2) = (
            &doc.fields[e1.field as usize],
            &doc.fields[e2.field as usize],
        );
        let mut exclusive = parents_exclusive;
        if !parents_exclusive {
            if let (Some(p1), Some(p2)) = (v.schema.ty(e1.parent()), v.schema.ty(e2.parent())) {
                exclusive =
                    p1.name != p2.name && p1.kind == Kind::Object && p2.kind == Kind::Object;
            }
        }
        let simple = |msg: String| Conflict {
            name: name.to_string(),
            reason: Reason::Message(msg),
            left: vec![f1.pos],
            right: vec![f2.pos],
        };
        if !exclusive {
            if f1.name != f2.name {
                return Some(simple(format!(
                    "\"{}\" and \"{}\" are different fields",
                    f1.name, f2.name
                )));
            }
            let (a1, a2) = (doc.args(f1.args), doc.args(f2.args));
            let same = a1.len() == a2.len()
                && a1.iter().all(|x| {
                    a2.iter()
                        .find(|y| y.name == x.name)
                        .is_some_and(|y| same_value(&x.value, &y.value))
                });
            if !same {
                return Some(simple("they have differing arguments".into()));
            }
        }
        let t1 = e1.def.map(|x| &x.ty);
        let t2 = e2.def.map(|x| &x.ty);
        if let (Some(t1), Some(t2)) = (t1, t2) {
            if type_conflict(v.schema, t1, t2) {
                return Some(simple(format!(
                    "they return conflicting types \"{t1}\" and \"{t2}\""
                )));
            }
        }
        if f1.set.0 == f1.set.1 || f2.set.0 == f2.set.1 {
            return None;
        }
        let p1 = t1.and_then(|t| v.schema.type_id(t.inner()));
        let p2 = t2.and_then(|t| v.schema.type_id(t.inner()));
        let sub = self.between_sub_sets(v, exclusive, p1, f1.set, p2, f2.set, visited);
        if sub.is_empty() {
            return None;
        }
        let mut left = vec![f1.pos];
        let mut right = vec![f2.pos];
        // graphql-tools' quirk, kept for the same locations: both sides list the sub-field
        // positions of the first side only
        for c in &sub {
            left.extend(&c.left);
            right.extend(&c.left);
        }
        Some(Conflict {
            name: name.to_string(),
            reason: Reason::Nested(sub.into_iter().map(|c| (c.name, c.reason)).collect()),
            left,
            right,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn between_sub_sets(
        &mut self,
        v: &Validator<'x, 'a>,
        exclusive: bool,
        p1: Option<u32>,
        r1: Range,
        p2: Option<u32>,
        r2: Range,
        visited: &mut Vec<&'a str>,
    ) -> Vec<Conflict> {
        let mut out = Vec::new();
        let c1 = self.fields(v, p1, r1);
        let c2 = self.fields(v, p2, r2);
        // the two sets' own fields against each other
        self.between(v, &mut out, exclusive, &c1.fields, &c2.fields, visited);
        // each side's fields against the fragments the other side spreads
        for f in &c2.fragment_names {
            self.fields_and_fragment(v, &mut out, &c1.fields, f, exclusive, visited);
        }
        for f in &c1.fragment_names {
            self.fields_and_fragment(v, &mut out, &c2.fields, f, exclusive, visited);
        }
        // every fragment one side spreads against every one the other side spreads
        for a in &c1.fragment_names {
            for b in &c2.fragment_names {
                self.between_fragments(v, &mut out, a, b, exclusive, visited);
            }
        }
        out
    }

    fn fields_and_fragment(
        &mut self,
        v: &Validator<'x, 'a>,
        out: &mut Vec<Conflict>,
        map: &FieldMap<'a, 'x>,
        name: &'a str,
        exclusive: bool,
        visited: &mut Vec<&'a str>,
    ) {
        let Some(&frag_index) = v.frags.get(name) else {
            return;
        };
        let c2 = self.fragment_fields(v, frag_index);
        if c2.fragment_names.contains(&name) {
            return;
        }
        // the fields against the fragment's own fields, then against the fragments it spreads
        self.between(v, out, exclusive, map, &c2.fields, visited);
        for &f in &c2.fragment_names {
            // skip a visited one only: stopping there missed `x` in
            // `{ x: id ...A } fragment A { ...B ...C } fragment C { ...B ...D } fragment D { x: name }`
            if visited.contains(&f) {
                continue;
            }
            visited.push(f);
            self.fields_and_fragment(v, out, map, f, exclusive, visited);
        }
    }

    fn between_fragments(
        &mut self,
        v: &Validator<'x, 'a>,
        out: &mut Vec<Conflict>,
        a: &'a str,
        b: &'a str,
        exclusive: bool,
        visited: &mut Vec<&'a str>,
    ) {
        if a == b {
            return;
        }
        if let Some(&mutex) = self.compared.get(&(a, b)) {
            if exclusive || !mutex {
                return;
            }
        }
        self.compared.insert((a, b), exclusive);
        self.compared.insert((b, a), exclusive);
        let (Some(&fa), Some(&fb)) = (v.frags.get(a), v.frags.get(b)) else {
            return;
        };
        let c1 = self.fragment_fields(v, fa);
        let c2 = self.fragment_fields(v, fb);
        // the two fragments' own fields, then each one against the fragments the other spreads
        self.between(v, out, exclusive, &c1.fields, &c2.fields, visited);
        for &f in &c2.fragment_names {
            self.between_fragments(v, out, a, f, exclusive, visited);
        }
        for &f in &c1.fragment_names {
            self.between_fragments(v, out, f, b, exclusive, visited);
        }
    }

    fn between(
        &mut self,
        v: &Validator<'x, 'a>,
        out: &mut Vec<Conflict>,
        exclusive: bool,
        fields1: &FieldMap<'a, 'x>,
        fields2: &FieldMap<'a, 'x>,
        visited: &mut Vec<&'a str>,
    ) {
        for (name, named1) in &fields1.list {
            let Some(named2) = fields2.get(name) else {
                continue;
            };
            for e1 in named1 {
                for e2 in named2 {
                    if let Some(c) = self.find_conflict(v, name, e1, e2, exclusive, visited) {
                        out.push(c);
                    }
                }
            }
        }
    }
}

impl<'x, 'a> Overlap<'x, 'a> {
    /// No conflict anywhere in the set, found without comparing every pair of fields: the
    /// spec's FieldsInSetCanMerge done once per response name. Fields with the same name
    /// must have the same shape, so each is compared to the first, then their sub-selections
    /// are checked together. The same goes for name and arguments, but only among fields that
    /// can meet: on the same object type, or on an abstract one. That's what the pairwise walk
    /// checks too, in linear time instead of quadratic.
    ///
    /// Only a sure "no conflict" counts. A conflict, or anything odd (repeated argument
    /// names), goes to the pairwise walk, which says what conflicts and where, word for word
    /// as before. So do documents with fragment spreads: the walk compares each fragment once,
    /// while writing them out here could cost far more.
    fn quick(&mut self, v: &Validator<'x, 'a>, parent: Option<u32>, r: Range) -> bool {
        #[cfg(test)]
        if PAIRWISE_ONLY.with(|x| x.get()) {
            return false;
        }
        let mut q = Quick {
            v,
            cleared: Vec::new(),
            shaped: Vec::new(),
        };
        let mut list = Vec::new();
        if !q.gather(parent, r, Check::ShapeAndNames, &mut list) {
            return false;
        }
        let ok = if self.shaped.contains(&set_key(parent, r)) {
            q.common(list)
        } else {
            q.both(list)
        };
        if !ok {
            return false;
        }
        #[cfg(test)]
        QUICK_CLEARED.with(|x| x.set(x.get() + 1));
        self.cleared.extend(q.cleared);
        self.shaped.extend(q.shaped);
        true
    }

    fn fragment_fields(&mut self, v: &Validator<'x, 'a>, frag_index: u32) -> Rc<Collected<'a, 'x>> {
        let f = &v.doc.frags[frag_index as usize];
        self.fields(v, v.schema.type_id(f.cond), f.set)
    }

    fn fields(
        &mut self,
        v: &Validator<'x, 'a>,
        parent: Option<u32>,
        r: Range,
    ) -> Rc<Collected<'a, 'x>> {
        self.collected
            .entry(set_key(parent, r))
            .or_insert_with(|| {
                let mut map = FieldMap::default();
                let mut names = Vec::new();
                v.collect_by_response_name(parent, r, &mut map, &mut names);
                Rc::new(Collected {
                    fields: map,
                    fragment_names: names,
                })
            })
            .clone()
    }
}

impl<'x, 'a> Validator<'x, 'a> {
    /// The fields of a set by response name, inline fragments written out, and the fragments
    /// it spreads
    fn collect_by_response_name(
        &self,
        parent: Option<u32>,
        r: Range,
        map: &mut FieldMap<'a, 'x>,
        names: &mut Vec<&'a str>,
    ) {
        let doc = self.doc;
        let parent_type: Option<&'x TypeDef<'x>> = self.schema.ty(parent);
        for &sel in doc.set(r) {
            match sel {
                Sel::Field(field_index) => {
                    let f = &doc.fields[field_index as usize];
                    let def = parent_type.and_then(|t| t.field(f.name));
                    let key = f.alias.unwrap_or(f.name);
                    let i = *map.ids.entry(key).or_insert_with(|| {
                        map.list.push((key, Vec::new()));
                        map.list.len() - 1
                    });
                    map.list[i].1.push(Entry::new(parent, field_index, def));
                }
                Sel::Spread(spread_index) => {
                    let name = doc.spreads[spread_index as usize].name;
                    if !names.contains(&name) {
                        names.push(name);
                    }
                }
                Sel::Inline(inline_index) => {
                    let inline = &doc.inlines[inline_index as usize];
                    // an unknown condition falls back to the parent type
                    let t = inline.cond.and_then(|c| self.schema.type_id(c)).or(parent);
                    self.collect_by_response_name(t, inline.set, map, names);
                }
            }
        }
    }
}

// List and non-null have to match, leaf types have to be the same
fn type_conflict(s: &Schema, t1: &Ty, t2: &Ty) -> bool {
    match (t1, t2) {
        (Ty::List(a), Ty::List(b)) => return type_conflict(s, a, b),
        (Ty::List(_), _) | (_, Ty::List(_)) => return true,
        (Ty::NonNull(a), Ty::NonNull(b)) => return type_conflict(s, a, b),
        (Ty::NonNull(_), _) | (_, Ty::NonNull(_)) => return true,
        _ => {}
    }
    let leaf = |t: &Ty| s.type_by_name(t.inner()).is_some_and(|t| t.is_leaf());
    if leaf(t1) || leaf(t2) {
        t1 != t2
    } else {
        false
    }
}

fn reason(r: &Reason) -> String {
    match r {
        Reason::Message(m) => m.clone(),
        Reason::Nested(list) => list
            .iter()
            .map(|(name, sub)| format!("subfields \"{}\" conflict because {}", name, reason(sub)))
            .collect::<Vec<_>>()
            .join(" and "),
    }
}

/// What the quick check looks at in a set
#[derive(Clone, Copy, PartialEq, Eq)]
enum Check {
    /// The response shape and the field names and arguments: nothing is left to compare after
    ShapeAndNames,
    /// The response shape only, the names are checked per object type later
    ShapeOnly,
}

struct Quick<'v, 'x, 'a> {
    v: &'v Validator<'x, 'a>,
    /// sets checked for shape and names both, by parent type: nothing left in them
    cleared: Vec<SetKey>,
    /// sets checked for shape only
    shaped: Vec<SetKey>,
}

impl<'x, 'a> Quick<'_, 'x, 'a> {
    /// The set's fields, inline fragments written out, each with the type it's on. `check` says
    /// what the caller is about to check the set for.
    fn gather(
        &mut self,
        parent: Option<u32>,
        r: Range,
        check: Check,
        out: &mut Vec<Entry<'x>>,
    ) -> bool {
        let doc = self.v.doc;
        if check == Check::ShapeAndNames {
            self.cleared.push(set_key(parent, r));
        } else {
            self.shaped.push(set_key(parent, r));
        }
        let parent_type: Option<&'x TypeDef<'x>> = self.v.schema.ty(parent);
        for &sel in doc.set(r) {
            match sel {
                Sel::Field(field_index) => {
                    let name = doc.fields[field_index as usize].name;
                    out.push(Entry::new(
                        parent,
                        field_index,
                        parent_type.and_then(|t| t.field(name)),
                    ));
                }
                Sel::Inline(inline_index) => {
                    let inline = &doc.inlines[inline_index as usize];
                    // like `collect`: an unknown condition falls back to the parent type
                    let t = inline
                        .cond
                        .and_then(|c| self.v.schema.type_id(c))
                        .or(parent);
                    if !self.gather(t, inline.set, check, out) {
                        return false;
                    }
                }
                // `quick` takes documents without spreads only
                Sel::Spread(_) => return false,
            }
        }
        true
    }

    /// The sub-selections of `fields`, together
    fn subs(&mut self, fields: &[Entry<'x>], check: Check) -> Option<Vec<Entry<'x>>> {
        let mut out = Vec::new();
        for e in fields {
            let set = self.v.doc.fields[e.field as usize].set;
            if set.0 == set.1 {
                continue;
            }
            let p = e.def.and_then(|x| self.v.schema.type_id(x.ty.inner()));
            if !self.gather(p, set, check, &mut out) {
                return None;
            }
        }
        Some(out)
    }

    /// Hands each name that's there more than once, with its fields, to `f`. A name that's
    /// there once has nothing to meet: its sub-selection is a set of its own, checked when
    /// the walk gets there.
    fn repeated(
        &mut self,
        mut list: Vec<Entry<'x>>,
        mut f: impl FnMut(&mut Self, &[Entry<'x>]) -> bool,
    ) -> bool {
        let doc = self.v.doc;
        let key = |e: &Entry| {
            let f = &doc.fields[e.field as usize];
            f.alias.unwrap_or(f.name)
        };
        list.sort_unstable_by(|a, b| key(a).cmp(key(b)));
        list.chunk_by(|a, b| key(a) == key(b))
            .filter(|g| g.len() > 1)
            .all(|g| f(self, g))
    }

    /// Same response shape: same lists and non-nulls, same leaf types
    fn same_shape(&self, fields: &[Entry<'x>]) -> bool {
        let mut defs = fields.iter().filter_map(|e| e.def);
        let Some(first) = defs.next() else {
            return true;
        };
        defs.all(|d| !type_conflict(self.v.schema, &first.ty, &d.ty))
    }

    /// The object type a field is on. One on an abstract (or unknown) type meets every field.
    fn obj(&self, e: &Entry) -> Option<u32> {
        self.v
            .schema
            .ty(e.parent())
            .filter(|t| t.kind == Kind::Object)
            .and(e.parent())
    }

    /// The object types fields with one name are on, when there's more than one: fields on
    /// different ones never meet
    fn object_types_if_several(&self, g: &[Entry<'x>]) -> Option<Vec<u32>> {
        let mut parts: Vec<u32> = g.iter().filter_map(|e| self.obj(e)).collect();
        parts.sort_unstable();
        parts.dedup();
        (parts.len() >= 2).then_some(parts)
    }

    /// Checks the fields of one response name that sit on several object types. A field on an
    /// abstract or unknown type meets all of them, so with one of those around every field has
    /// to be the same field with the same arguments. Fields on the same object type are compared
    /// with each other, and their sub-selections are checked together. The caller checks the
    /// response shape.
    fn split(&mut self, g: &[Entry<'x>], parts: &[u32]) -> bool {
        let loose = g.iter().any(|e| self.obj(e).is_none());
        if loose {
            if !self.same(g) {
                return false;
            }
            // its sub-selection would meet each object type's: rare, left to the pairwise walk
            let doc = self.v.doc;
            let deep = g.iter().any(|e| {
                let set = doc.fields[e.field as usize].set;
                self.obj(e).is_none() && set.0 != set.1
            });
            if deep {
                return false;
            }
        }
        for &t in parts {
            let part: Vec<Entry<'x>> = g
                .iter()
                .filter(|e| self.obj(e) == Some(t))
                .copied()
                .collect();
            if part.len() < 2 {
                continue;
            }
            if !loose && !self.same(&part) {
                return false;
            }
            let Some(sub) = self.subs(&part, Check::ShapeAndNames) else {
                return false;
            };
            if !self.common(sub) {
                return false;
            }
        }
        true
    }

    /// Shape and names, for fields that all meet
    fn both(&mut self, list: Vec<Entry<'x>>) -> bool {
        self.repeated(list, |q, g| {
            if !q.same_shape(g) {
                return false;
            }
            let Some(parts) = q.object_types_if_several(g) else {
                return q.same(g)
                    && q.subs(g, Check::ShapeAndNames)
                        .is_some_and(|sub| q.both(sub));
            };
            q.subs(g, Check::ShapeOnly).is_some_and(|sub| q.shape(sub)) && q.split(g, &parts)
        })
    }

    /// Shape only, at every depth
    fn shape(&mut self, list: Vec<Entry<'x>>) -> bool {
        self.repeated(list, |q, g| {
            q.same_shape(g) && q.subs(g, Check::ShapeOnly).is_some_and(|sub| q.shape(sub))
        })
    }

    /// Names only, for fields that can meet, at every depth
    fn common(&mut self, list: Vec<Entry<'x>>) -> bool {
        self.repeated(list, |q, g| {
            let Some(parts) = q.object_types_if_several(g) else {
                return q.same(g)
                    && q.subs(g, Check::ShapeAndNames)
                        .is_some_and(|sub| q.common(sub));
            };
            q.split(g, &parts)
        })
    }

    /// All the same field with the same arguments
    fn same(&self, fields: &[Entry<'x>]) -> bool {
        let doc = self.v.doc;
        let Some((first, rest)) = fields.split_first() else {
            return true;
        };
        let f1 = &doc.fields[first.field as usize];
        let a1 = doc.args(f1.args);
        // with an argument repeated, "the same" isn't one thing
        let repeats = |a: &[super::doc::Arg]| {
            a.iter()
                .enumerate()
                .any(|(i, x)| a[i + 1..].iter().any(|y| y.name == x.name))
        };
        if !rest.is_empty() && repeats(a1) {
            return false;
        }
        rest.iter().all(|e| {
            let f2 = &doc.fields[e.field as usize];
            let a2 = doc.args(f2.args);
            f1.name == f2.name
                && a1.len() == a2.len()
                && !repeats(a2)
                && a1.iter().all(|x| {
                    a2.iter()
                        .find(|y| y.name == x.name)
                        .is_some_and(|y| same_value(&x.value, &y.value))
                })
        })
    }
}
