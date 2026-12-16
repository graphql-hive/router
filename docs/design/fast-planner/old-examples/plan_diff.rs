// throwaway: every corpus op through two routers, the main planner and the fast pipeline (strict),
// against fake subgraphs that answer anything with made-up but consistent data. Then the two
// client responses get compared, and every subgraph request is checked against what that
// subgraph can actually resolve.
//
// usage: plan_diff <all.tsv> <router-bin> <workdir> <out> [jobs] [only-names-file]
//
// Fake data: an object has an id, a scalar is hash(id, field, args), a child object's id is
// hash(id, field, args, index). Key fields carry the id itself, so `_entities` gets it back from
// the representation, which keeps every subgraph agreeing on the same entity. Lists have 1-2
// items and nothing is ever null, so a null in a response means some plan didn't fetch it.
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use graphql_tools::parser::query as q;
use graphql_tools::parser::schema as s;
use http_body_util::{BodyExt, Full};
use serde_json::{json, Map, Value as J};
use xxhash_rust::xxh3::xxh3_64;

type QDoc = q::Document<'static, String>;
type Sel = q::Selection<'static, String>;
type TRef = s::Type<'static, String>;

#[derive(Default)]
struct Fd {
    ty: Option<TRef>,
    args: Vec<(String, Option<J>)>,
    // (graph, external, requires, provides, used_overridden)
    joins: Vec<(Option<String>, bool, Option<String>, Option<String>, bool)>,
}

#[derive(Default)]
struct Ty {
    kind: u8, // 0 scalar 1 object 2 interface 3 union 4 enum 5 input
    fields: HashMap<String, Fd>,
    implements: Vec<String>,
    members: Vec<String>,
    enum_values: Vec<String>,
    inputs: Vec<(String, TRef, bool)>,
    // graph -> (keys, is interface object)
    graphs: HashMap<String, (Vec<String>, bool)>,
    owner: Option<String>,
    implements_in: HashMap<String, Vec<String>>,
    members_in: HashMap<String, Vec<String>>,
    key_fields: HashSet<String>,
}

struct Schema {
    types: HashMap<String, Ty>,
    query: String,
    mutation: String,
    possible: HashMap<String, Vec<String>>,
}

fn named(t: &TRef) -> &str {
    match t {
        s::Type::NamedType(n) => n,
        s::Type::ListType(i) | s::Type::NonNullType(i) => named(i),
    }
}

fn cval(v: &s::Value<'static, String>, vars: &Map<String, J>) -> J {
    use s::Value::*;
    match v {
        Variable(n) => vars.get(n.as_str()).cloned().unwrap_or(J::Null),
        Int(i) => json!(i.as_i64()),
        Float(f) => json!(f),
        String(x) => json!(x),
        Boolean(b) => json!(b),
        Null => J::Null,
        Enum(e) => json!(e),
        List(l) => J::Array(l.iter().map(|x| cval(x, vars)).collect()),
        Object(o) => J::Object(o.iter().map(|(k, x)| (k.clone(), cval(x, vars))).collect()),
    }
}

fn darg<'a>(
    d: &'a s::Directive<'static, String>,
    n: &str,
) -> Option<&'a s::Value<'static, String>> {
    d.arguments.iter().find(|(k, _)| k == n).map(|(_, v)| v)
}
fn dstr(d: &s::Directive<'static, String>, n: &str) -> Option<String> {
    match darg(d, n)? {
        s::Value::String(x) => Some(x.clone()),
        s::Value::Enum(x) => Some(x.clone()),
        _ => None,
    }
}
fn dbool(d: &s::Directive<'static, String>, n: &str) -> bool {
    matches!(darg(d, n), Some(s::Value::Boolean(true)))
}

/// Top-level field names of a field set like "id org { id }"
fn top_names(fs: &str) -> Vec<String> {
    let src = format!("{{{fs}}}");
    let Ok(doc) = q::parse_query::<String>(&src) else {
        return vec![];
    };
    let doc = doc.into_static();
    let mut out = vec![];
    if let Some(q::Definition::Operation(q::OperationDefinition::SelectionSet(ss))) =
        doc.definitions.first()
    {
        for it in &ss.items {
            if let q::Selection::Field(f) = it {
                out.push(f.name.clone());
            }
        }
    }
    out
}

fn load_schema(sdl: &str) -> Schema {
    let doc = s::parse_schema::<String>(sdl).unwrap().into_static();
    let mut types: HashMap<String, Ty> = HashMap::new();
    let (mut query, mut mutation) = ("Query".to_string(), "Mutation".to_string());
    let fields_of = |fs: &[s::Field<'static, String>], t: &mut Ty| {
        for f in fs {
            let mut fd = Fd {
                ty: Some(f.field_type.clone()),
                args: f
                    .arguments
                    .iter()
                    .map(|a| {
                        (
                            a.name.clone(),
                            a.default_value.as_ref().map(|v| cval(v, &Map::new())),
                        )
                    })
                    .collect(),
                joins: vec![],
            };
            for d in &f.directives {
                if d.name == "join__field" {
                    fd.joins.push((
                        dstr(d, "graph"),
                        dbool(d, "external"),
                        dstr(d, "requires"),
                        dstr(d, "provides"),
                        dbool(d, "usedOverridden"),
                    ));
                }
            }
            t.fields.insert(f.name.clone(), fd);
        }
    };
    let joins_of = |ds: &[s::Directive<'static, String>], t: &mut Ty| {
        for d in ds {
            match d.name.as_str() {
                "join__type" => {
                    let g = dstr(d, "graph").unwrap_or_default();
                    let e = t.graphs.entry(g).or_default();
                    if let Some(k) = dstr(d, "key") {
                        for n in top_names(&k) {
                            t.key_fields.insert(n);
                        }
                        e.0.push(k);
                    }
                    e.1 |= dbool(d, "isInterfaceObject");
                }
                "join__owner" => t.owner = dstr(d, "graph"),
                "join__implements" => t
                    .implements_in
                    .entry(dstr(d, "graph").unwrap_or_default())
                    .or_default()
                    .push(dstr(d, "interface").unwrap_or_default()),
                "join__unionMember" => t
                    .members_in
                    .entry(dstr(d, "graph").unwrap_or_default())
                    .or_default()
                    .push(dstr(d, "member").unwrap_or_default()),
                _ => {}
            }
        }
    };
    for def in &doc.definitions {
        match def {
            s::Definition::SchemaDefinition(sd) => {
                if let Some(x) = &sd.query {
                    query = x.clone()
                }
                if let Some(x) = &sd.mutation {
                    mutation = x.clone()
                }
            }
            s::Definition::TypeDefinition(td) => {
                let mut t = Ty::default();
                let name = match td {
                    s::TypeDefinition::Scalar(x) => x.name.clone(),
                    s::TypeDefinition::Object(x) => {
                        t.kind = 1;
                        t.implements = x.implements_interfaces.clone();
                        fields_of(&x.fields, &mut t);
                        joins_of(&x.directives, &mut t);
                        x.name.clone()
                    }
                    s::TypeDefinition::Interface(x) => {
                        t.kind = 2;
                        t.implements = x.implements_interfaces.clone();
                        fields_of(&x.fields, &mut t);
                        joins_of(&x.directives, &mut t);
                        x.name.clone()
                    }
                    s::TypeDefinition::Union(x) => {
                        t.kind = 3;
                        t.members = x.types.clone();
                        joins_of(&x.directives, &mut t);
                        x.name.clone()
                    }
                    s::TypeDefinition::Enum(x) => {
                        t.kind = 4;
                        t.enum_values = x.values.iter().map(|v| v.name.clone()).collect();
                        x.name.clone()
                    }
                    s::TypeDefinition::InputObject(x) => {
                        t.kind = 5;
                        t.inputs = x
                            .fields
                            .iter()
                            .map(|f| {
                                (
                                    f.name.clone(),
                                    f.value_type.clone(),
                                    f.default_value.is_some(),
                                )
                            })
                            .collect();
                        x.name.clone()
                    }
                };
                types.insert(name, t);
            }
            _ => {}
        }
    }
    let mut possible: HashMap<String, Vec<String>> = HashMap::new();
    for (n, t) in &types {
        if t.kind == 1 {
            for i in &t.implements {
                possible.entry(i.clone()).or_default().push(n.clone());
            }
        }
        if t.kind == 3 {
            possible.insert(n.clone(), t.members.clone());
        }
    }
    for v in possible.values_mut() {
        v.sort();
    }
    Schema {
        types,
        query,
        mutation,
        possible,
    }
}

// ---------- the fake subgraph ----------

static INTS: std::sync::LazyLock<Mutex<HashMap<i64, u64>>> =
    std::sync::LazyLock::new(Default::default);

fn h(id: u64, parts: &[&str]) -> u64 {
    let mut b = id.to_le_bytes().to_vec();
    for p in parts {
        b.extend_from_slice(p.as_bytes());
        b.push(0);
    }
    xxh3_64(&b)
}

struct Ctx<'a> {
    s: &'a Schema,
    g: &'a str,
    doc: &'a QDoc,
    vars: &'a Map<String, J>,
    errors: Vec<String>,
}

impl<'a> Ctx<'a> {
    fn frag(&self, name: &str) -> Option<&'a q::FragmentDefinition<'static, String>> {
        self.doc.definitions.iter().find_map(|d| match d {
            q::Definition::Fragment(f) if f.name == name => Some(f),
            _ => None,
        })
    }

    fn included(&self, ds: &[q::Directive<'static, String>]) -> bool {
        for d in ds {
            let v = d
                .arguments
                .iter()
                .find(|(k, _)| k == "if")
                .map(|(_, v)| cval(v, self.vars));
            let on = v.and_then(|v| v.as_bool()).unwrap_or(false);
            if d.name == "skip" && on {
                return false;
            }
            if d.name == "include" && !on {
                return false;
            }
        }
        true
    }

    /// The type this subgraph sees for object type `t`: itself, or an interface object
    fn seen_as(&self, t: &str) -> Option<&'a str> {
        let ty = self.s.types.get(t)?;
        if ty.graphs.is_empty() || ty.graphs.contains_key(self.g) {
            return Some(self.s.types.get_key_value(t)?.0);
        }
        for i in &ty.implements {
            if let Some(it) = self.s.types.get(i) {
                if it.graphs.get(self.g).is_some_and(|x| x.1) {
                    return Some(self.s.types.get_key_value(i.as_str())?.0);
                }
            }
        }
        None
    }

    fn type_matches(&self, cond: &str, concrete: &str, seen: &str) -> bool {
        cond == concrete
            || cond == seen
            || self
                .s
                .possible
                .get(cond)
                .is_some_and(|p| p.iter().any(|x| x == concrete))
    }

    fn pick(&self, abs: &str, id: u64) -> String {
        if self
            .s
            .types
            .get(abs)
            .is_some_and(|t| t.graphs.get(self.g).is_some_and(|x| x.1))
        {
            return abs.to_string();
        }
        let all = self.s.possible.get(abs).cloned().unwrap_or_default();
        if all.is_empty() {
            return abs.to_string();
        }
        let first = &all[(h(id, &["t"]) % all.len() as u64) as usize];
        if self.seen_as(first).is_some() {
            return first.clone();
        }
        let known: Vec<&String> = all.iter().filter(|t| self.seen_as(t).is_some()).collect();
        if known.is_empty() {
            return first.clone();
        }
        known[(h(id, &["t"]) % known.len() as u64) as usize].clone()
    }

    fn args(&self, fd: &Fd, given: &[(String, q::Value<'static, String>)]) -> String {
        let mut m: Vec<(String, J)> = fd
            .args
            .iter()
            .filter_map(|(n, d)| d.clone().map(|d| (n.clone(), d)))
            .collect();
        for (n, v) in given {
            let v = cval(v, self.vars);
            m.retain(|(k, _)| k != n);
            if !v.is_null() {
                m.push((n.clone(), v));
            }
        }
        m.sort_by(|a, b| a.0.cmp(&b.0));
        let m: Vec<(String, J)> = m.into_iter().map(|(k, v)| (k, canonical(v))).collect();
        serde_json::to_string(&m).unwrap()
    }

    /// Can this subgraph resolve `field` on `seen`? `prov`: the field set a parent @provides
    fn check(&mut self, seen: &str, field: &str, fd: &Fd, prov: &Option<Vec<String>>, path: &str) {
        let ty = &self.s.types[seen];
        if fd.joins.is_empty() {
            if let Some(o) = &ty.owner {
                if o != self.g
                    && !ty.graphs.get(self.g).is_some_and(|x| {
                        !x.0.is_empty() && top_names(&x.0.join(" ")).iter().any(|k| k == field)
                    })
                {
                    self.errors.push(format!(
                        "{} can't resolve {seen}.{field} (owner {o}) at {path}",
                        self.g
                    ));
                }
            }
            return;
        }
        let mine: Vec<_> = fd
            .joins
            .iter()
            .filter(|j| j.0.as_deref().is_none_or(|g| g == self.g))
            .collect();
        if mine.is_empty() {
            self.errors
                .push(format!("{} can't resolve {seen}.{field} at {path}", self.g));
            return;
        }
        if mine.iter().all(|j| j.4) {
            self.errors.push(format!(
                "{} asked for overridden {seen}.{field} at {path}",
                self.g
            ));
            return;
        }
        if mine.iter().all(|j| j.1) {
            let key = ty
                .graphs
                .get(self.g)
                .is_some_and(|x| x.0.iter().any(|k| top_names(k).iter().any(|n| n == field)));
            let provided = prov.as_ref().is_some_and(|p| p.iter().any(|n| n == field));
            if !key && !provided {
                self.errors.push(format!(
                    "{} asked for external {seen}.{field} at {path}",
                    self.g
                ));
            }
        }
    }

    fn object(
        &mut self,
        concrete: &str,
        id: u64,
        sels: &[Sel],
        prov: &Option<Vec<String>>,
        path: &str,
        out: &mut Map<String, J>,
    ) {
        let Some(seen) = self
            .seen_as(concrete)
            .or_else(|| self.s.types.get_key_value(concrete).map(|x| x.0.as_str()))
        else {
            self.errors
                .push(format!("{}: unknown type {concrete} at {path}", self.g));
            return;
        };
        if self.seen_as(concrete).is_none() {
            self.errors
                .push(format!("{} doesn't know type {concrete} at {path}", self.g));
        }
        for sel in sels {
            match sel {
                q::Selection::Field(f) => {
                    if !self.included(&f.directives) {
                        continue;
                    }
                    let key = f.alias.clone().unwrap_or_else(|| f.name.clone());
                    let v = self.field(concrete, seen, id, f, prov, &format!("{path}.{key}"));
                    match (out.get_mut(&key), v) {
                        (Some(J::Object(a)), J::Object(b)) => merge(a, b),
                        (Some(J::Array(a)), J::Array(b)) => merge_list(a, b),
                        (_, v) => {
                            out.insert(key, v);
                        }
                    }
                }
                q::Selection::InlineFragment(fr) => {
                    if !self.included(&fr.directives) {
                        continue;
                    }
                    if let Some(q::TypeCondition::On(c)) = &fr.type_condition {
                        if !self.type_matches(c, concrete, seen) {
                            continue;
                        }
                    }
                    self.object(concrete, id, &fr.selection_set.items, prov, path, out);
                }
                q::Selection::FragmentSpread(sp) => {
                    if !self.included(&sp.directives) {
                        continue;
                    }
                    let Some(fd) = self.frag(&sp.fragment_name) else {
                        self.errors
                            .push(format!("unknown fragment {}", sp.fragment_name));
                        continue;
                    };
                    let q::TypeCondition::On(c) = &fd.type_condition;
                    if !self.type_matches(c, concrete, seen) {
                        continue;
                    }
                    self.object(concrete, id, &fd.selection_set.items, prov, path, out);
                }
            }
        }
    }

    fn field(
        &mut self,
        concrete: &str,
        seen: &str,
        id: u64,
        f: &q::Field<'static, String>,
        prov: &Option<Vec<String>>,
        path: &str,
    ) -> J {
        if f.name == "__typename" {
            return json!(seen);
        }
        if f.name == "_entities" && seen == self.s.query {
            return self.entities(f, path);
        }
        let s = self.s;
        let Some(fd) = s.types[seen]
            .fields
            .get(&f.name)
            .or_else(|| s.types.get(concrete).and_then(|t| t.fields.get(&f.name)))
        else {
            self.errors
                .push(format!("{}: no field {seen}.{} at {path}", self.g, f.name));
            return J::Null;
        };
        self.check(seen, &f.name, fd, prov, path);
        let args = self.args(fd, &f.arguments);
        let is_key = s.types[seen].key_fields.contains(&f.name)
            || s.types
                .get(concrete)
                .is_some_and(|t| t.key_fields.contains(&f.name));
        let child_prov = fd
            .joins
            .iter()
            .find(|j| j.0.as_deref() == Some(self.g))
            .and_then(|j| j.3.as_ref())
            .map(|p| p.clone());
        let child_prov = child_prov.map(|p| top_names(&p));
        let cid = if is_key { id } else { h(id, &[&f.name, &args]) };
        if std::env::var_os("PD_LOG").is_some() && args != "[]" {
            self.errors
                .push(format!("ARG {} {path} {args} id {id:x}", self.g));
        }
        self.value(
            fd.ty.as_ref().unwrap(),
            cid,
            is_key,
            &f.name,
            &args,
            &f.selection_set.items,
            &child_prov,
            path,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn value(
        &mut self,
        t: &TRef,
        id: u64,
        is_key: bool,
        fname: &str,
        args: &str,
        sels: &[Sel],
        prov: &Option<Vec<String>>,
        path: &str,
    ) -> J {
        match t {
            s::Type::NonNullType(i) => self.value(i, id, is_key, fname, args, sels, prov, path),
            s::Type::ListType(i) => {
                let n = 1 + h(id, &["len"]) % 2;
                J::Array(
                    (0..n)
                        .map(|k| {
                            self.value(
                                i,
                                h(id, &[&k.to_string()]),
                                false,
                                fname,
                                args,
                                sels,
                                prov,
                                &format!("{path}.{k}"),
                            )
                        })
                        .collect(),
                )
            }
            s::Type::NamedType(n) => {
                let s = self.s;
                let Some(ty) = s.types.get(n.as_str()) else {
                    return scalar(n, id, is_key, fname, args);
                };
                match ty.kind {
                    1 => {
                        let id = singleton(s, n).unwrap_or(id);
                        let mut m = Map::new();
                        self.object(n, id, sels, prov, path, &mut m);
                        J::Object(m)
                    }
                    2 | 3 => {
                        let c = self.pick(n, id);
                        let id = singleton(s, &c).unwrap_or(id);
                        let mut m = Map::new();
                        self.object(&c, id, sels, prov, path, &mut m);
                        J::Object(m)
                    }
                    4 => json!(ty
                        .enum_values
                        .get((h(id, &[fname, args]) % ty.enum_values.len().max(1) as u64) as usize)
                        .cloned()
                        .unwrap_or_default()),
                    _ => scalar(n, id, is_key, fname, args),
                }
            }
        }
    }

    fn entities(&mut self, f: &q::Field<'static, String>, path: &str) -> J {
        let reps = f
            .arguments
            .iter()
            .find(|(k, _)| k == "representations")
            .map(|(_, v)| cval(v, self.vars))
            .unwrap_or(J::Null);
        let J::Array(reps) = reps else {
            self.errors
                .push(format!("{}: _entities without representations", self.g));
            return J::Null;
        };
        let mut out = vec![];
        for (i, rep) in reps.iter().enumerate() {
            let tn = rep
                .get("__typename")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let keys = self.s.types.get(&tn).map(|t| &t.key_fields);
            let Some(id) = recover(rep, keys).or_else(|| singleton(self.s, &tn)) else {
                self.errors.push(format!(
                    "{}: can't find an id in representation {rep} at {path}",
                    self.g
                ));
                out.push(J::Null);
                continue;
            };
            self.check_requires(&tn, rep, &f.selection_set.items, path);
            // the subgraph that owns an interface answers with the object type, not the interface
            let concrete = self.pick(&tn, id);
            let mut m = Map::new();
            self.object(
                &concrete,
                id,
                &f.selection_set.items,
                &None,
                &format!("{path}.{i}"),
                &mut m,
            );
            out.push(J::Object(m));
        }
        J::Array(out)
    }

    /// Every @requires field of a selected field has to be in the representation
    fn check_requires(&mut self, tn: &str, rep: &J, sels: &[Sel], path: &str) {
        let s = self.s;
        let mut names = vec![];
        self.collect(tn, sels, &mut names);
        for n in names {
            let Some(fd) = s.types.get(tn).and_then(|t| t.fields.get(&n)) else {
                continue;
            };
            for j in &fd.joins {
                if j.0.as_deref() != Some(self.g) {
                    continue;
                }
                let Some(r) = &j.2 else { continue };
                for need in top_names(r) {
                    if rep.get(&need).is_none() {
                        self.errors.push(format!(
                            "{}: {tn}.{n} requires {need}, missing from representation at {path}",
                            self.g
                        ));
                    }
                }
            }
        }
    }

    fn collect(&self, tn: &str, sels: &[Sel], out: &mut Vec<String>) {
        for sel in sels {
            match sel {
                q::Selection::Field(f) => out.push(f.name.clone()),
                q::Selection::InlineFragment(fr) => {
                    if let Some(q::TypeCondition::On(c)) = &fr.type_condition {
                        if !self.type_matches(c, tn, tn) {
                            continue;
                        }
                    }
                    self.collect(tn, &fr.selection_set.items, out)
                }
                q::Selection::FragmentSpread(sp) => {
                    if let Some(fd) = self.frag(&sp.fragment_name) {
                        self.collect(tn, &fd.selection_set.items, out)
                    }
                }
            }
        }
    }
}

/// Same value, keys sorted, so input object field order doesn't matter
fn canonical(v: J) -> J {
    match v {
        J::Object(m) => {
            let mut kv: Vec<(String, J)> = m.into_iter().map(|(k, v)| (k, canonical(v))).collect();
            kv.sort_by(|a, b| a.0.cmp(&b.0));
            J::Object(kv.into_iter().collect())
        }
        J::Array(a) => J::Array(a.into_iter().map(canonical).collect()),
        v => v,
    }
}

fn merge(a: &mut Map<String, J>, b: Map<String, J>) {
    for (k, v) in b {
        match (a.get_mut(&k), v) {
            (Some(J::Object(x)), J::Object(y)) => merge(x, y),
            (Some(J::Array(x)), J::Array(y)) => merge_list(x, y),
            (None, v) => {
                a.insert(k, v);
            }
            _ => {}
        }
    }
}
fn merge_list(a: &mut [J], b: Vec<J>) {
    for (x, y) in a.iter_mut().zip(b) {
        match (x, y) {
            (J::Object(x), J::Object(y)) => merge(x, y),
            (J::Array(x), J::Array(y)) => merge_list(x, y),
            _ => {}
        }
    }
}

/// An entity keyed by `__typename` alone: one per type
fn singleton(s: &Schema, t: &str) -> Option<u64> {
    let ty = s.types.get(t)?;
    (!ty.key_fields.is_empty() && ty.key_fields.iter().all(|k| k == "__typename"))
        .then(|| h(0, &[t]))
}

fn scalar(ty: &str, id: u64, is_key: bool, fname: &str, args: &str) -> J {
    let v = h(id, &[fname, args]);
    match ty {
        "Int" if is_key => {
            let n = (id % 2_000_000_000) as i64 + 1;
            INTS.lock().unwrap().insert(n, id);
            json!(n)
        }
        "Int" => json!((v % 1000) as i64),
        "Float" => json!((v % 1000) as f64 / 10.0),
        "Boolean" => json!(v & 1 == 1),
        _ if is_key => json!(format!("k{id:x}")),
        _ => json!(format!("s{:x}", v & 0xffffff)),
    }
}

/// The id from a representation's key fields (`keys`: the type's key field names, None below
/// the top, where a composite key's objects carry the same id)
fn recover(rep: &J, keys: Option<&HashSet<String>>) -> Option<u64> {
    let J::Object(m) = rep else { return None };
    for (k, v) in m {
        if k == "__typename" {
            continue;
        }
        if keys.is_some_and(|ks| !ks.contains(k)) {
            continue;
        }
        match v {
            J::String(x) if x.starts_with('k') => {
                if let Ok(id) = u64::from_str_radix(&x[1..], 16) {
                    return Some(id);
                }
            }
            J::Number(n) => {
                if let Some(id) = n
                    .as_i64()
                    .and_then(|n| INTS.lock().unwrap().get(&n).copied())
                {
                    return Some(id);
                }
            }
            J::Object(_) => {
                if let Some(id) = recover(v, None) {
                    return Some(id);
                }
            }
            _ => {}
        }
    }
    None
}

struct Mock {
    schemas: Mutex<HashMap<usize, Arc<Schema>>>,
    paths: Vec<String>,
    // (supergraph, side) -> problems and requests since the last take
    log: Mutex<HashMap<(usize, u8), (Vec<String>, usize)>>,
}

fn answer(mock: &Mock, path: &str, body: &[u8]) -> J {
    let mut it = path.trim_start_matches('/').split('/');
    let sg: usize = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
    let side = it.next().unwrap_or("m").as_bytes()[0];
    let graph = it.next().unwrap_or("").to_string();
    let schema = {
        let mut m = mock.schemas.lock().unwrap();
        m.entry(sg)
            .or_insert_with(|| {
                Arc::new(load_schema(
                    &std::fs::read_to_string(&mock.paths[sg]).unwrap(),
                ))
            })
            .clone()
    };
    let req: J = serde_json::from_slice(body).unwrap_or(J::Null);
    let text = req.get("query").and_then(|v| v.as_str()).unwrap_or("");
    let vars = req
        .get("variables")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let (data, errors) = match q::parse_query::<String>(text) {
        Err(e) => (
            J::Null,
            vec![format!("{graph}: request doesn't parse: {e}")],
        ),
        Ok(doc) => {
            let doc = doc.into_static();
            let mut cx = Ctx {
                s: &schema,
                g: &graph,
                doc: &doc,
                vars: &vars,
                errors: vec![],
            };
            let op = doc.definitions.iter().find_map(|d| match d {
                q::Definition::Operation(o) => Some(o),
                _ => None,
            });
            let (root, sels) = match op {
                Some(q::OperationDefinition::Mutation(m)) => {
                    (schema.mutation.clone(), &m.selection_set.items)
                }
                Some(q::OperationDefinition::Query(x)) => {
                    (schema.query.clone(), &x.selection_set.items)
                }
                Some(q::OperationDefinition::SelectionSet(x)) => (schema.query.clone(), &x.items),
                _ => (schema.query.clone(), &Vec::new()),
            };
            let mut m = Map::new();
            cx.object(&root, h(0, &[&root]), sels, &None, "", &mut m);
            (J::Object(m), cx.errors)
        }
    };
    let mut log = mock.log.lock().unwrap();
    let e = log.entry((sg, side)).or_default();
    e.0.extend(errors);
    if std::env::var_os("PD_LOG").is_some() {
        e.0.push(format!("REQ {graph} {}", String::from_utf8_lossy(body)));
    }
    e.1 += 1;
    json!({ "data": data })
}

async fn serve(mock: Arc<Mock>, port: u16) {
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    let l = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap();
    loop {
        let (st, _) = l.accept().await.unwrap();
        let mock = mock.clone();
        tokio::spawn(async move {
            let svc = service_fn(move |r: hyper::Request<hyper::body::Incoming>| {
                let mock = mock.clone();
                async move {
                    let path = r.uri().path().to_string();
                    let body = r
                        .into_body()
                        .collect()
                        .await
                        .map(|b| b.to_bytes())
                        .unwrap_or_default();
                    let out = tokio::task::spawn_blocking(move || {
                        serde_json::to_vec(&answer(&mock, &path, &body)).unwrap()
                    })
                    .await
                    .unwrap();
                    Ok::<_, Infallible>(
                        hyper::Response::builder()
                            .header("content-type", "application/json")
                            .body(Full::new(Bytes::from(out)))
                            .unwrap(),
                    )
                }
            });
            let _ = http1::Builder::new()
                .serve_connection(hyper_util::rt::TokioIo::new(st), svc)
                .await;
        });
    }
}

// ---------- the driver ----------

fn gen_input(s: &Schema, t: &TRef, flag: bool, depth: u32) -> J {
    match t {
        s::Type::NonNullType(i) => gen_input(s, i, flag, depth),
        s::Type::ListType(i) => json!([gen_input(s, i, flag, depth)]),
        s::Type::NamedType(n) => match n.as_str() {
            "Int" => json!(1),
            "Float" => json!(1.5),
            "Boolean" => json!(flag),
            "ID" => json!("1"),
            "String" => json!("s"),
            _ => match s.types.get(n.as_str()) {
                Some(ty) if ty.kind == 4 => {
                    json!(ty.enum_values.first().cloned().unwrap_or_default())
                }
                Some(ty) if ty.kind == 5 && depth < 6 => {
                    let mut m = Map::new();
                    for (f, ft, has_default) in &ty.inputs {
                        if matches!(ft, s::Type::NonNullType(_)) && !has_default {
                            m.insert(f.clone(), gen_input(s, ft, flag, depth + 1));
                        }
                    }
                    J::Object(m)
                }
                _ => json!("x"),
            },
        },
    }
}

/// One set of variables, two when a Boolean decides something (all true, all false)
fn variable_sets(s: &Schema, query: &str) -> Vec<J> {
    let Ok(doc) = q::parse_query::<String>(query) else {
        return vec![json!({})];
    };
    let mut defs = vec![];
    for d in &doc.definitions {
        if let q::Definition::Operation(q::OperationDefinition::Query(x)) = d {
            defs = x.variable_definitions.clone()
        }
        if let q::Definition::Operation(q::OperationDefinition::Mutation(x)) = d {
            defs = x.variable_definitions.clone()
        }
    }
    let has_bool = defs
        .iter()
        .any(|d| named(&s_type(&d.var_type)) == "Boolean");
    let mut out = vec![];
    for flag in if has_bool {
        vec![true, false]
    } else {
        vec![true]
    } {
        let mut m = Map::new();
        for d in &defs {
            if d.default_value.is_some() && named(&s_type(&d.var_type)) != "Boolean" {
                continue;
            }
            m.insert(d.name.clone(), gen_input(s, &s_type(&d.var_type), flag, 0));
        }
        out.push(J::Object(m));
    }
    out
}

fn s_type(t: &q::Type<'_, String>) -> TRef {
    match t {
        q::Type::NamedType(n) => s::Type::NamedType(n.clone()),
        q::Type::ListType(i) => s::Type::ListType(Box::new(s_type(i))),
        q::Type::NonNullType(i) => s::Type::NonNullType(Box::new(s_type(i))),
    }
}

fn has_null(v: &J) -> bool {
    match v {
        J::Null => true,
        J::Array(a) => a.iter().any(has_null),
        J::Object(m) => m.values().any(has_null),
        _ => false,
    }
}

fn rewrite(sdl: &str, port: u16, sg: usize, side: char) -> String {
    let mut out = String::with_capacity(sdl.len());
    let mut prev = String::new();
    for line in sdl.split_inclusive('\n') {
        let t = line.trim_start();
        let first = t.split_whitespace().next().unwrap_or("").to_string();
        // the enum value can sit on the line before its @join__graph
        let e = if first.starts_with('@') {
            prev.clone()
        } else {
            first.clone()
        };
        if !t.is_empty() {
            prev = first;
        }
        if t.contains("@join__graph(") {
            if let Some(i) = line.find("url: \"") {
                let j = line[i + 6..].find('"').unwrap() + i + 6;
                out.push_str(&line[..i + 6]);
                out.push_str(&format!("http://127.0.0.1:{port}/{sg}/{side}/{e}"));
                out.push_str(&line[j..]);
                continue;
            }
        }
        out.push_str(line);
    }
    out
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let (tsv, router, work, out_path) = (&a[0], a[1].clone(), a[2].clone(), a[3].clone());
    let jobs: usize = a.get(4).and_then(|x| x.parse().ok()).unwrap_or(6);
    let only: Option<HashSet<String>> = a.get(5).map(|p| {
        std::fs::read_to_string(p)
            .unwrap()
            .lines()
            .map(|l| l.to_string())
            .collect()
    });
    let text = std::fs::read_to_string(tsv).unwrap();
    let mut by_sg: Vec<(String, Vec<(String, String)>)> = vec![];
    let mut idx: HashMap<String, usize> = HashMap::new();
    for l in text.lines() {
        let v: Vec<&str> = l.splitn(3, '\t').collect();
        if v.len() < 3 {
            continue;
        }
        if only.as_ref().is_some_and(|o| !o.contains(v[0])) {
            continue;
        }
        let i = *idx.entry(v[1].to_string()).or_insert_with(|| {
            by_sg.push((v[1].to_string(), vec![]));
            by_sg.len() - 1
        });
        by_sg[i].1.push((v[0].to_string(), v[2].to_string()));
    }
    std::fs::create_dir_all(format!("{work}/diffs")).unwrap();
    std::fs::write(
        format!("{work}/router.config.yaml"),
        "log:\n  level: error\nerror_masking:\n  all:\n    enabled: false\n",
    )
    .unwrap();
    let mock_port = 18700u16;
    let mut paths = vec![];
    for (i, (sg, _)) in by_sg.iter().enumerate() {
        let sdl = std::fs::read_to_string(sg).unwrap_or_default();
        let p = format!("{work}/sg{i}.graphql");
        std::fs::write(&p, &sdl).unwrap();
        std::fs::write(
            format!("{work}/sg{i}.m.graphql"),
            rewrite(&sdl, mock_port, i, 'm'),
        )
        .unwrap();
        std::fs::write(
            format!("{work}/sg{i}.f.graphql"),
            rewrite(&sdl, mock_port, i, 'f'),
        )
        .unwrap();
        paths.push(p);
    }
    let mock = Arc::new(Mock {
        schemas: Default::default(),
        paths,
        log: Default::default(),
    });
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let results: Arc<Mutex<Vec<String>>> = Default::default();
    let total: usize = by_sg.iter().map(|x| x.1.len()).sum();
    eprintln!("{} supergraphs, {total} ops", by_sg.len());
    let by_sg = Arc::new(by_sg);
    let next = Arc::new(AtomicUsize::new(0));
    let done_ops = Arc::new(AtomicUsize::new(0));
    rt.block_on(async {
        tokio::spawn(serve(mock.clone(), mock_port));
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap();
        let mut hs = vec![];
        for j in 0..jobs {
            let (by_sg, next, mock, client, router, work, results, done_ops) = (
                by_sg.clone(),
                next.clone(),
                mock.clone(),
                client.clone(),
                router.clone(),
                work.clone(),
                results.clone(),
                done_ops.clone(),
            );
            hs.push(tokio::spawn(async move {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some((_, ops)) = by_sg.get(i) else { return };
                    let lines = run_sg(i, ops, j, &mock, &client, &router, &work).await;
                    let n = done_ops.fetch_add(ops.len(), Ordering::Relaxed) + ops.len();
                    eprintln!("sg {i} done, {n} ops");
                    results.lock().unwrap().extend(lines);
                }
            }));
        }
        for hd in hs {
            hd.await.unwrap();
        }
    });
    let mut r = results.lock().unwrap().clone();
    r.sort();
    std::fs::write(&out_path, r.join("\n") + "\n").unwrap();
}

async fn start(
    router: &str,
    work: &str,
    sdl: &str,
    port: u16,
    mode: &str,
) -> Option<tokio::process::Child> {
    let child = tokio::process::Command::new(router)
        .current_dir(work)
        .env("PORT", port.to_string())
        .env("HOST", "127.0.0.1")
        .env("SUPERGRAPH_FILE_PATH", sdl)
        .env("ROUTER_HTTP_WORKERS", "1")
        .env("LOG_LEVEL", "error")
        .env("QUERY_PLANNER_EXPERIMENTAL_FAST_PIPELINE", mode)
        .stdout(
            std::fs::File::create(format!("{work}/router-{port}.out"))
                .map(std::process::Stdio::from)
                .unwrap_or(std::process::Stdio::null()),
        )
        .stderr(
            std::fs::File::create(format!("{work}/router-{port}.log"))
                .map(std::process::Stdio::from)
                .unwrap_or(std::process::Stdio::null()),
        )
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let url = format!("http://127.0.0.1:{port}/readiness");
    for _ in 0..600 {
        if reqwest::get(&url)
            .await
            .is_ok_and(|r| r.status().is_success())
        {
            return Some(child);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    None
}

async fn run_sg(
    i: usize,
    ops: &[(String, String)],
    job: usize,
    mock: &Mock,
    client: &reqwest::Client,
    router: &str,
    work: &str,
) -> Vec<String> {
    let (pm, pf) = (20000 + job as u16 * 2, 20001 + job as u16 * 2);
    let m = start(router, work, &format!("{work}/sg{i}.m.graphql"), pm, "off").await;
    let f = start(
        router,
        work,
        &format!("{work}/sg{i}.f.graphql"),
        pf,
        "strict",
    )
    .await;
    let (Some(_m), Some(_f)) = (m, f) else {
        return ops
            .iter()
            .map(|(n, _)| format!("{n}\tROUTER_START"))
            .collect();
    };
    let schema = {
        let mut s = mock.schemas.lock().unwrap();
        s.entry(i)
            .or_insert_with(|| {
                Arc::new(load_schema(
                    &std::fs::read_to_string(&mock.paths[i]).unwrap(),
                ))
            })
            .clone()
    };
    let mut out = vec![];
    for (name, query) in ops {
        if query.contains("@defer") || query.trim_start().starts_with("subscription") {
            out.push(format!("{name}\tSKIP defer/subscription"));
            continue;
        }
        for (k, vars) in variable_sets(&schema, query).into_iter().enumerate() {
            let body = json!({ "query": query, "variables": vars });
            let mut got = vec![];
            for (port, side) in [(pm, b'm'), (pf, b'f')] {
                mock.log.lock().unwrap().remove(&(i, side));
                let r = client
                    .post(format!("http://127.0.0.1:{port}/graphql"))
                    .json(&body)
                    .send()
                    .await;
                let text = match r {
                    Ok(r) => r.text().await.unwrap_or_default(),
                    Err(e) => format!("{{\"transport\":\"{e}\"}}"),
                };
                let (errs, n) = mock
                    .log
                    .lock()
                    .unwrap()
                    .remove(&(i, side))
                    .unwrap_or_default();
                got.push((text, errs, n));
            }
            out.push(compare(name, k, query, &body, &got, work));
        }
    }
    out
}

fn compare(
    name: &str,
    k: usize,
    query: &str,
    body: &J,
    got: &[(String, Vec<String>, usize)],
    work: &str,
) -> String {
    let (mt, me, mn) = &got[0];
    let (ft, fe, fn_) = &got[1];
    let mj: J = serde_json::from_str(mt).unwrap_or(J::Null);
    let fj: J = serde_json::from_str(ft).unwrap_or(J::Null);
    let side = |j: &J, errs: &Vec<String>| -> String {
        let mut t = vec![];
        if j.get("errors").is_some() {
            t.push("errors".to_string())
        }
        if j.get("data").is_some_and(has_null) {
            t.push("nulls".to_string())
        }
        if j.get("data").is_none() {
            t.push("nodata".to_string())
        }
        if !errs.is_empty() {
            t.push(format!("bad-requests({})", errs.len()))
        }
        if t.is_empty() {
            "clean".into()
        } else {
            t.join("+")
        }
    };
    let (ms, fs) = (side(&mj, me), side(&fj, fe));
    let same = if mt == ft {
        "same"
    } else if mj == fj {
        "same-unordered"
    } else {
        "differ"
    };
    let line = format!("{name}#{k}\t{same}\tmain {ms} ({mn} sg reqs)\tfast {fs} ({fn_} sg reqs)");
    if same != "same" || ms != "clean" || fs != "clean" {
        let file = format!("{work}/diffs/{}.{k}.txt", name.replace('/', "_"));
        let txt = format!(
            "{line}\n\n# query\n{query}\n\n# body\n{body}\n\n# main\n{mt}\n\n# main bad requests\n{}\n\n# fast\n{ft}\n\n# fast bad requests\n{}\n",
            me.join("\n"),
            fe.join("\n")
        );
        let _ = std::fs::write(file, txt);
    }
    line
}
