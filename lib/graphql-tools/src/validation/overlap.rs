// OverlappingFieldsCanBeMerged, step for step what graphql-tools does (it follows graphql-js),
// so the conflicts and their order come out the same. Two of its quirks stay: a nested conflict
// points at the first field twice, and only the first side's sub-field positions are kept.

use super::doc::{Range, Sel, Ty};
use super::fmt::same_value;
use super::schema::{FieldDef, Schema, TypeDef, NONE};
use super::validate::V;
use crate::lex::FxMap;
use std::rc::Rc;

#[derive(Default)]
pub struct Overlap<'x, 'a> {
    /// (a, b) -> mutually exclusive, both ways
    compared: FxMap<(&'a str, &'a str), bool>,
    /// fields and spreads of a selection set seen from a parent type, they never change during
    /// a walk and the same sets get compared over and over
    collected: FxMap<(u32, Range), Rc<Collected<'a, 'x>>>,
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

#[derive(Clone, Copy)]
struct Entry<'x> {
    parent: u32,
    field: u32,
    def: Option<&'x FieldDef<'x>>,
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
    pub fn within(&mut self, v: &mut V<'x, 'a>, parent: u32, r: Range) {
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
            if let (Some(p1), Some(p2)) = (cx.s.ty(e1.parent), cx.s.ty(e2.parent)) {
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
        let p1 = t1.map_or(NONE, |t| cx.s.type_id(t.inner()));
        let p2 = t2.map_or(NONE, |t| cx.s.type_id(t.inner()));
        let sub = self.between_sub_sets(cx, exclusive, p1, f1.set, p2, f2.set, visited);
        if sub.is_empty() {
            return None;
        }
        let mut left = vec![f1.pos];
        let mut right = vec![f1.pos];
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
        p1: u32,
        r1: Range,
        p2: u32,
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
    fn fragment_fields(&mut self, cx: &Cx<'_, 'x, 'a>, fi: u32) -> Rc<Collected<'a, 'x>> {
        let f = &cx.v.d.frags[fi as usize];
        self.fields(cx, cx.s.type_id(f.cond), f.set)
    }

    fn fields(&mut self, cx: &Cx<'_, 'x, 'a>, parent: u32, r: Range) -> Rc<Collected<'a, 'x>> {
        self.collected
            .entry((parent, r))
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
    fn collect(&self, parent: u32, r: Range, map: &mut FieldMap<'a, 'x>, names: &mut Vec<&'a str>) {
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
                    map.list[i].1.push(Entry {
                        parent,
                        field: fi,
                        def,
                    });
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
                    let t = fr
                        .cond
                        .map(|c| self.s.type_id(c))
                        .filter(|&t| t != NONE)
                        .unwrap_or(parent);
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
