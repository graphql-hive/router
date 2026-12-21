// OverlappingFieldsCanBeMerged, step for step what graphql-tools does (it follows graphql-js),
// so the conflicts and their order come out the same. One of its quirks stays: a nested conflict
// keeps only the first side's sub-field positions.

use super::doc::{Range, Sel, Ty};
use super::fmt::same_value;
use super::schema::{FieldDef, Kind, Schema, TypeDef};
use super::validate::V;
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
    clear: HashSet<SetKey, BuildHasherDefault<crate::lex::Fx>>,
    /// sets the quick check went through for shape only, at every depth: names are left
    shaped: HashSet<SetKey, BuildHasherDefault<crate::lex::Fx>>,
}

type Collected<'a, 'x> = (FieldMap<'a, 'x>, Vec<&'a str>);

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

struct Cx<'v, 'x, 'a> {
    s: &'x Schema<'x>,
    v: &'v V<'x, 'a>,
}

impl<'x, 'a> Overlap<'x, 'a> {
    pub fn within(&mut self, v: &mut V<'x, 'a>, parent: Option<u32>, r: Range) {
        // documents with spreads always take the walk below, skip the lookups
        let quick = v.d.spreads.is_empty();
        if quick && (self.clear.contains(&set_key(parent, r)) || self.quick(v, parent, r)) {
            return;
        }
        let mut visited = Vec::new();
        let conflicts = {
            let cx = Cx { s: v.s, v };
            let collected = self.fields(&cx, parent, r);
            let (map, names) = &*collected;
            let mut out = Vec::new();
            // (A) within the fields of this set
            for (name, fields) in &map.list {
                for (i, a) in fields.iter().enumerate() {
                    for b in &fields[i + 1..] {
                        if let Some(c) = self.find_conflict(&cx, name, a, b, false, &mut visited) {
                            out.push(c);
                        }
                    }
                }
            }
            // (B) and (C), against each fragment spread here and between them
            for (i, f1) in names.iter().enumerate() {
                self.fields_and_fragment(&cx, &mut out, map, f1, false, &mut visited);
                for f2 in &names[i + 1..] {
                    self.between_fragments(&cx, &mut out, f1, f2, false, &mut visited);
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
        cx: &Cx<'_, 'x, 'a>,
        name: &str,
        e1: &Entry<'x>,
        e2: &Entry<'x>,
        parents_exclusive: bool,
        visited: &mut Vec<&'a str>,
    ) -> Option<Conflict> {
        let d = cx.v.d;
        let (f1, f2) = (&d.fields[e1.field as usize], &d.fields[e2.field as usize]);
        let mut exclusive = parents_exclusive;
        if !parents_exclusive {
            if let (Some(p1), Some(p2)) = (cx.s.ty(e1.parent()), cx.s.ty(e2.parent())) {
                exclusive = p1.name != p2.name
                    && p1.kind == super::schema::Kind::Object
                    && p2.kind == super::schema::Kind::Object;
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
            let (a1, a2) = (d.args(f1.args), d.args(f2.args));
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
            if type_conflict(cx.s, t1, t2) {
                return Some(simple(format!(
                    "they return conflicting types \"{t1}\" and \"{t2}\""
                )));
            }
        }
        if f1.set.0 == f1.set.1 || f2.set.0 == f2.set.1 {
            return None;
        }
        let p1 = t1.and_then(|t| cx.s.type_id(t.inner()));
        let p2 = t2.and_then(|t| cx.s.type_id(t.inner()));
        let sub = self.between_sub_sets(cx, exclusive, p1, f1.set, p2, f2.set, visited);
        if sub.is_empty() {
            return None;
        }
        let mut left = vec![f1.pos];
        let mut right = vec![f2.pos];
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
        cx: &Cx<'_, 'x, 'a>,
        exclusive: bool,
        p1: Option<u32>,
        r1: Range,
        p2: Option<u32>,
        r2: Range,
        visited: &mut Vec<&'a str>,
    ) -> Vec<Conflict> {
        let mut out = Vec::new();
        let c1 = self.fields(cx, p1, r1);
        let c2 = self.fields(cx, p2, r2);
        let ((m1, n1), (m2, n2)) = (&*c1, &*c2);
        // (H)
        self.between(cx, &mut out, exclusive, m1, m2, visited);
        // (I)
        for f in n2 {
            self.fields_and_fragment(cx, &mut out, m1, f, exclusive, visited);
        }
        for f in n1 {
            self.fields_and_fragment(cx, &mut out, m2, f, exclusive, visited);
        }
        // (J)
        for a in n1 {
            for b in n2 {
                self.between_fragments(cx, &mut out, a, b, exclusive, visited);
            }
        }
        out
    }

    fn fields_and_fragment(
        &mut self,
        cx: &Cx<'_, 'x, 'a>,
        out: &mut Vec<Conflict>,
        map: &FieldMap<'a, 'x>,
        name: &'a str,
        exclusive: bool,
        visited: &mut Vec<&'a str>,
    ) {
        let Some(&fi) = cx.v.frags.get(name) else {
            return;
        };
        let c2 = self.fragment_fields(cx, fi);
        let (m2, n2) = &*c2;
        if n2.contains(&name) {
            return;
        }
        self.between(cx, out, exclusive, map, m2, visited);
        for &f in n2 {
            // skip a visited one only: stopping there missed `x` in
            // `{ x: id ...A } fragment A { ...B ...C } fragment C { ...B ...D } fragment D { x: name }`
            if visited.contains(&f) {
                continue;
            }
            visited.push(f);
            self.fields_and_fragment(cx, out, map, f, exclusive, visited);
        }
    }

    fn between_fragments(
        &mut self,
        cx: &Cx<'_, 'x, 'a>,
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
        let (Some(&fa), Some(&fb)) = (cx.v.frags.get(a), cx.v.frags.get(b)) else {
            return;
        };
        let c1 = self.fragment_fields(cx, fa);
        let c2 = self.fragment_fields(cx, fb);
        let ((m1, n1), (m2, n2)) = (&*c1, &*c2);
        // (F)
        self.between(cx, out, exclusive, m1, m2, visited);
        // (G)
        for &f in n2 {
            self.between_fragments(cx, out, a, f, exclusive, visited);
        }
        for &f in n1 {
            self.between_fragments(cx, out, f, b, exclusive, visited);
        }
    }

    fn between(
        &mut self,
        cx: &Cx<'_, 'x, 'a>,
        out: &mut Vec<Conflict>,
        exclusive: bool,
        m1: &FieldMap<'a, 'x>,
        m2: &FieldMap<'a, 'x>,
        visited: &mut Vec<&'a str>,
    ) {
        for (name, fields1) in &m1.list {
            let Some(fields2) = m2.get(name) else {
                continue;
            };
            for e1 in fields1 {
                for e2 in fields2 {
                    if let Some(c) = self.find_conflict(cx, name, e1, e2, exclusive, visited) {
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
    fn quick(&mut self, v: &V<'x, 'a>, parent: Option<u32>, r: Range) -> bool {
        #[cfg(test)]
        if PAIRWISE_ONLY.with(|x| x.get()) {
            return false;
        }
        let mut q = Quick {
            s: v.s,
            v,
            seen: Vec::new(),
            shaped: Vec::new(),
        };
        let mut list = Vec::new();
        if !q.gather(parent, r, true, &mut list) {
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
        self.clear.extend(q.seen);
        self.shaped.extend(q.shaped);
        true
    }

    fn fragment_fields(&mut self, cx: &Cx<'_, 'x, 'a>, fi: u32) -> Rc<Collected<'a, 'x>> {
        let f = &cx.v.d.frags[fi as usize];
        self.fields(cx, cx.s.type_id(f.cond), f.set)
    }

    fn fields(
        &mut self,
        cx: &Cx<'_, 'x, 'a>,
        parent: Option<u32>,
        r: Range,
    ) -> Rc<Collected<'a, 'x>> {
        self.collected
            .entry(set_key(parent, r))
            .or_insert_with(|| {
                let mut map = FieldMap::default();
                let mut names = Vec::new();
                cx.collect(parent, r, &mut map, &mut names);
                Rc::new((map, names))
            })
            .clone()
    }
}

impl<'x, 'a> Cx<'_, 'x, 'a> {
    fn collect(
        &self,
        parent: Option<u32>,
        r: Range,
        map: &mut FieldMap<'a, 'x>,
        names: &mut Vec<&'a str>,
    ) {
        let d = self.v.d;
        let pt: Option<&'x TypeDef<'x>> = self.s.ty(parent);
        for &sel in d.set(r) {
            match sel {
                Sel::Field(fi) => {
                    let f = &d.fields[fi as usize];
                    let def = pt.and_then(|t| t.field(f.name));
                    let key = f.alias.unwrap_or(f.name);
                    let i = *map.ids.entry(key).or_insert_with(|| {
                        map.list.push((key, Vec::new()));
                        map.list.len() - 1
                    });
                    map.list[i].1.push(Entry::new(parent, fi, def));
                }
                Sel::Spread(si) => {
                    let name = d.spreads[si as usize].name;
                    if !names.contains(&name) {
                        names.push(name);
                    }
                }
                Sel::Inline(ii) => {
                    let fr = &d.inlines[ii as usize];
                    // an unknown condition falls back to the parent type
                    let t = fr.cond.and_then(|c| self.s.type_id(c)).or(parent);
                    self.collect(t, fr.set, map, names);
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

struct Quick<'v, 'x, 'a> {
    s: &'x Schema<'x>,
    v: &'v V<'x, 'a>,
    /// sets checked for shape and names both, by parent type: nothing left in them
    seen: Vec<SetKey>,
    /// sets checked for shape only
    shaped: Vec<SetKey>,
}

impl<'x, 'a> Quick<'_, 'x, 'a> {
    /// The set's fields, inline fragments written out, each with the type it's on. `mark`:
    /// the set gets checked for names too, not only for shape.
    fn gather(
        &mut self,
        parent: Option<u32>,
        r: Range,
        mark: bool,
        out: &mut Vec<Entry<'x>>,
    ) -> bool {
        let d = self.v.d;
        if mark {
            self.seen.push(set_key(parent, r));
        } else {
            self.shaped.push(set_key(parent, r));
        }
        let pt: Option<&'x TypeDef<'x>> = self.s.ty(parent);
        for &sel in d.set(r) {
            match sel {
                Sel::Field(fi) => {
                    let name = d.fields[fi as usize].name;
                    out.push(Entry::new(parent, fi, pt.and_then(|t| t.field(name))));
                }
                Sel::Inline(ii) => {
                    let fr = &d.inlines[ii as usize];
                    // like `collect`: an unknown condition falls back to the parent type
                    let t = fr.cond.and_then(|c| self.s.type_id(c)).or(parent);
                    if !self.gather(t, fr.set, mark, out) {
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
    fn subs(&mut self, fields: &[Entry<'x>], mark: bool) -> Option<Vec<Entry<'x>>> {
        let mut out = Vec::new();
        for e in fields {
            let set = self.v.d.fields[e.field as usize].set;
            if set.0 == set.1 {
                continue;
            }
            let p = e.def.and_then(|x| self.s.type_id(x.ty.inner()));
            if !self.gather(p, set, mark, &mut out) {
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
        let d = self.v.d;
        let key = |e: &Entry| {
            let f = &d.fields[e.field as usize];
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
        defs.all(|d| !type_conflict(self.s, &first.ty, &d.ty))
    }

    /// The object type a field is on. One on an abstract (or unknown) type meets every field.
    fn obj(&self, e: &Entry) -> Option<u32> {
        self.s
            .ty(e.parent())
            .filter(|t| t.kind == Kind::Object)
            .and(e.parent())
    }

    /// The object types fields with one name are on, when there's more than one: fields on
    /// different ones never meet
    fn parts(&self, g: &[Entry<'x>]) -> Vec<u32> {
        let mut parts: Vec<u32> = g.iter().filter_map(|e| self.obj(e)).collect();
        parts.sort_unstable();
        parts.dedup();
        if parts.len() < 2 {
            parts.clear();
        }
        parts
    }

    /// Fields on more than one object type, the ones in between too: their names are checked,
    /// and the sub-selections of each object type's (shape is checked apart)
    fn split(&mut self, g: &[Entry<'x>], parts: &[u32]) -> bool {
        let loose = g.iter().any(|e| self.obj(e).is_none());
        if loose {
            if !self.same(g) {
                return false;
            }
            // its sub-selection would meet each object type's: rare, left to the pairwise walk
            let d = self.v.d;
            let deep = g.iter().any(|e| {
                let set = d.fields[e.field as usize].set;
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
            let Some(sub) = self.subs(&part, true) else {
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
            let parts = q.parts(g);
            if parts.is_empty() {
                return q.same(g) && q.subs(g, true).is_some_and(|sub| q.both(sub));
            }
            q.subs(g, false).is_some_and(|sub| q.shape(sub)) && q.split(g, &parts)
        })
    }

    /// Shape only, at every depth
    fn shape(&mut self, list: Vec<Entry<'x>>) -> bool {
        self.repeated(list, |q, g| {
            q.same_shape(g) && q.subs(g, false).is_some_and(|sub| q.shape(sub))
        })
    }

    /// Names only, for fields that can meet, at every depth
    fn common(&mut self, list: Vec<Entry<'x>>) -> bool {
        self.repeated(list, |q, g| {
            let parts = q.parts(g);
            if parts.is_empty() {
                return q.same(g) && q.subs(g, true).is_some_and(|sub| q.common(sub));
            }
            q.split(g, &parts)
        })
    }

    /// All the same field with the same arguments
    fn same(&self, fields: &[Entry<'x>]) -> bool {
        let d = self.v.d;
        let Some((first, rest)) = fields.split_first() else {
            return true;
        };
        let f1 = &d.fields[first.field as usize];
        let a1 = d.args(f1.args);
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
            let f2 = &d.fields[e.field as usize];
            let a2 = d.args(f2.args);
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
