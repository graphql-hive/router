// Slow reference checks. These expand fragments and possible types on purpose,
// so they stay independent from how the planner avoids doing that.
//
// 1. ownership: every field a fetch to subgraph G selects on object type T is
//    resolvable by G on T; every entity fetch's key fields (and __typename) are
//    selected by its parent fetch at that path.
// 2. coverage: every (path, object type, response key) the client asked for is
//    selected by a fetch whose subgraph resolves it, unless that object type
//    can't show up there (no subgraph that produced the parent returns it).

use super::lex::FxMap;
use super::op::Sel;
use super::plan::{Plan, SelectionKind};
use super::print::Request;
use super::schema::{KeySel, SubgraphId, TypeId, NONE};

struct C<'a> {
    p: &'a Plan<'a, 'a>,
    paths: FxMap<(u32, &'a str), u32>,
    /// (path, object type, response key) -> fetches selecting it
    planned: FxMap<(u32, TypeId, &'a str), Vec<u32>>,
    /// (path, object type, response key) selected by a fetch that can resolve it
    resolved: FxMap<(u32, TypeId, &'a str), ()>,
    cur: u32,
    depth: u32,
    /// (fetch, path, object type, field) for fields with @requires, and whether at the entity root
    req_uses: Vec<(u32, u32, TypeId, u32, bool)>,
    // (child path, parent object type) -> (subgraph, field return type)
    producers: FxMap<(u32, TypeId), Vec<(SubgraphId, TypeId)>>,
    errors: Vec<String>,
    /// (path, object type) the parent fetch can actually have there
    seen: FxMap<(u32, TypeId, SubgraphId), ()>,
    pub wasted: usize,
}

pub fn run<'a>(p: &'a Plan<'a, 'a>, reqs: &[Request]) -> Vec<String> {
    let mut syntax = Vec::new();
    for (i, r) in reqs.iter().enumerate() {
        // every emitted operation must parse, with no empty selections
        if let Err(e) = super::op::parse(&r.text, p.s) {
            syntax.push(format!("syntax: request {i}: {e}"));
        }
        if has_empty_selection(&r.text) {
            syntax.push(format!("syntax: request {i} has an empty selection"));
        }
    }
    let mut c = C {
        p,
        paths: FxMap::default(),
        planned: FxMap::default(),
        resolved: FxMap::default(),
        producers: FxMap::default(),
        errors: Vec::new(),
        seen: FxMap::default(),
        wasted: 0,
        cur: 0,
        depth: 0,
        req_uses: Vec::new(),
    };
    c.plan_side();
    c.key_side();
    c.requires_side();
    c.wave_side();
    let s = c.p.s;
    let root = c.p.root_ty();
    let _ = s;
    c.client(c.p.op.root, 0, &[root], &[]);
    c.errors.extend(syntax);
    c.errors.sort();
    c.errors.dedup();
    if c.wasted > 0 {
        println!(
            "note: {} entity representation types can never match at their path (wasted, harmless)",
            c.wasted
        );
    }
    c.errors
}

impl<'a> C<'a> {
    fn path(&mut self, parent: u32, key: &'a str) -> u32 {
        let n = self.paths.len() as u32 + 1;
        *self.paths.entry((parent, key)).or_insert(n)
    }

    fn plan_path(&mut self, path: u32) -> u32 {
        let mut cp = 0;
        for (k, _, _) in self.p.paths.segments(path) {
            cp = self.path(cp, self.p.key_name(k));
        }
        cp
    }

    fn plan_side(&mut self) {
        let p = self.p;
        for (i, x) in p.fetches.iter().enumerate() {
            self.cur = i as u32;
            self.depth = 0;
            let path = self.plan_path(x.path);
            let types: Vec<TypeId> = if x.is_entity() {
                let mut v = Vec::new();
                for r in &x.reps {
                    self.objects(r.ty, x.sg, &mut v);
                }
                v
            } else if x.is_nested_query {
                vec![p.s.query]
            } else {
                vec![p.root_ty()]
            };
            self.plan_children(x.root, x.sg, path, &types, None);
        }
    }

    // `prov`: what a parent field's @provides lets this subgraph resolve here
    fn plan_children(
        &mut self,
        n: u32,
        sg: SubgraphId,
        path: u32,
        types: &[TypeId],
        prov: Option<&'a KeySel>,
    ) {
        let kids: Vec<u32> = self.p.children(n).collect();
        for k in kids {
            self.plan_node(k, sg, path, types, prov);
        }
    }

    /// The provided sub-selection for `name` on object `o`, if provided.
    fn provided(&self, prov: Option<&'a KeySel>, o: TypeId, name: u32) -> Option<&'a KeySel> {
        let k = prov?;
        let tname = self.p.s.ty(o).name;
        let under =
            k.on.iter()
                .filter(|(t, _)| *t == tname)
                .flat_map(|(_, sub)| &sub.fields);
        k.fields
            .iter()
            .chain(under)
            .find(|(n, _)| *n == name)
            .map(|(_, sub)| sub)
    }

    fn plan_node(
        &mut self,
        n: u32,
        sg: SubgraphId,
        path: u32,
        types: &[TypeId],
        prov: Option<&'a KeySel>,
    ) {
        let (p, s, op) = (self.p, self.p.s, self.p.op);
        match p.nodes[n as usize].kind {
            SelectionKind::Root => self.plan_children(n, sg, path, types, prov),
            SelectionKind::Cond(_) | SelectionKind::Not(_) | SelectionKind::NoneOf(_) => {
                self.plan_children(n, sg, path, types, prov)
            }
            SelectionKind::On(t) => {
                let ts = self.filter(types, s.type_name(t));
                self.plan_children(n, sg, path, &ts, prov);
            }
            SelectionKind::Inline(iid) => {
                let ts = match op.inlines[iid as usize].cond {
                    Some(c) => self.filter(types, op.text(c)),
                    None => types.to_vec(),
                };
                self.plan_children(n, sg, path, &ts, prov);
            }
            SelectionKind::Shared(root, _) | SelectionKind::Unit(root, _) => {
                self.plan_children(root, sg, path, types, prov)
            }
            SelectionKind::Spread(v, _) => {
                let v = &p.variants[v as usize];
                let ts = self.filter(types, s.type_name(v.ty));
                self.plan_children(v.root, sg, path, &ts, prov);
            }
            SelectionKind::Field(_)
            | SelectionKind::Added(_)
            | SelectionKind::Req(_)
            | SelectionKind::Typed(..) => {
                let (name, key) = match p.nodes[n as usize].kind {
                    // renamed back to the written key in the response
                    SelectionKind::Field(fid) | SelectionKind::Typed(fid, _) => {
                        let f = &op.fields[fid as usize];
                        (f.name, op.text(f.alias.unwrap_or(f.name_span)))
                    }
                    SelectionKind::Added(nm) => (nm, s.names.name(nm)),
                    SelectionKind::Req(i) => {
                        let (nm, args, tag) = &p.reqf[i as usize];
                        (
                            *nm,
                            &*Box::leak(
                                super::plan::req_alias(s.names.name(*nm), args, *tag)
                                    .into_boxed_str(),
                            ),
                        )
                    }
                    _ => unreachable!(),
                };
                let has_kids = p.nodes[n as usize].first_child != NONE;
                let cp = if has_kids { self.path(path, key) } else { NONE };
                let mut child_types = Vec::new();
                let mut child_prov = None;
                for &o in types {
                    // an interface object stands for all the interface's objects
                    for &x in std::iter::once(&o).chain(
                        if s.is_object(o) {
                            &[][..]
                        } else {
                            &s.ty(o).possible[..]
                        }
                        .iter()
                        .map(|(x, _)| x),
                    ) {
                        self.seen.insert((path, x, sg), ());
                        self.planned
                            .entry((path, x, key))
                            .or_default()
                            .push(self.cur);
                    }
                    if name == s.typename {
                        continue;
                    }
                    let Some(f) = s.field(o, name) else {
                        self.errors
                            .push(format!("ownership: {} has no field {key}", s.type_name(o)));
                        continue;
                    };
                    // in place when a parent's @provides gives what it requires
                    let req_given = || {
                        p.s.requires[&(f, sg)]
                            .fields
                            .iter()
                            .all(|(n, _)| self.provided(prov, o, *n).is_some())
                            && !p.s.requires[&(f, sg)].fields.is_empty()
                    };
                    if p.has_req(f, sg) && !req_given() {
                        let top = self.depth == 0 && p.fetches[self.cur as usize].is_entity();
                        self.req_uses.push((self.cur, path, o, f, top));
                    }
                    let given = self.provided(prov, o, name);
                    if let Some(k) = s.provides.get(&(f, sg)).or(given) {
                        child_prov = Some(k);
                    }
                    if s.owns(f, sg) || given.is_some() {
                        self.resolved.insert((path, o, key), ());
                        if !s.is_object(o) {
                            for &(x, _) in &s.ty(o).possible {
                                self.resolved.insert((path, x, key), ());
                            }
                        }
                    } else {
                        self.errors.push(format!(
                            "ownership: {} can't resolve {}.{}",
                            s.sg_names[sg as usize],
                            s.type_name(o),
                            s.names.name(name)
                        ));
                    }
                    if !has_kids {
                        continue;
                    }
                    let r = s.fields[f as usize].ret;
                    self.producers.entry((cp, o)).or_default().push((sg, r));
                    if !s.is_object(o) {
                        for &(x, _) in &s.ty(o).possible {
                            self.producers.entry((cp, x)).or_default().push((sg, r));
                        }
                    }
                    self.objects(r, sg, &mut child_types);
                }
                if !has_kids {
                    return;
                }
                child_types.sort_unstable();
                child_types.dedup();
                self.depth += 1;
                self.plan_children(n, sg, cp, &child_types, child_prov);
                self.depth -= 1;
            }
        }
    }

    /// What can be at a `t` position in `sg`: its objects there, or the
    /// interface itself where it's an interface object.
    fn objects(&self, t: TypeId, sg: SubgraphId, out: &mut Vec<TypeId>) {
        let s = self.p.s;
        if s.is_object(t) || s.is_iobj(t, sg) {
            out.push(t);
            return;
        }
        let mut v = Vec::new();
        s.possible_in(t, sg, &mut v);
        out.extend(v);
    }

    fn filter(&self, types: &[TypeId], cond: &str) -> Vec<TypeId> {
        let s = self.p.s;
        let Some(c) = s.type_by_name(cond) else {
            return Vec::new();
        };
        let poss = &s.ty(c).possible;
        let has = |o: TypeId| {
            poss.get(poss.partition_point(|e| e.0 < o))
                .is_some_and(|e| e.0 == o)
        };
        types
            .iter()
            .copied()
            .filter(|&o| o == c || has(o))
            .collect()
    }

    fn key_side(&mut self) {
        let p = self.p;
        for (i, x) in p.fetches.iter().enumerate() {
            if !x.is_entity() {
                continue;
            }
            let path = self.plan_path(x.path);
            let psg = p.fetches[x.parent as usize].sg;
            for r in &x.reps {
                let shows = self.seen.contains_key(&(path, r.ty, psg))
                    || (!p.s.is_object(r.ty)
                        && p.s
                            .ty(r.ty)
                            .possible
                            .iter()
                            .any(|&(x, _)| self.seen.contains_key(&(path, x, psg))));
                if !shows {
                    // that type never shows up there: a useless rep, not a broken one
                    self.wasted += 1;
                    if std::env::var("DP_DEBUG").is_ok() {
                        println!(
                            "wasted: fetch {i} {} at {} parent {}",
                            p.s.type_name(r.ty),
                            super::print::path_string(p, x.path),
                            x.parent
                        );
                    }
                    continue;
                }
                let at = super::print::path_string(p, x.path);
                self.need(
                    &[x.parent],
                    path,
                    r.ty,
                    "__typename",
                    &super::schema::KeySel::default(),
                    i,
                    &at,
                );
                // key fields may come from fetches it waits for
                let mut from = vec![x.parent];
                from.extend(&x.extra_dependencies);
                for (n, sub) in &p.s.ty(r.ty).keys[r.key as usize].sel.fields {
                    self.need(&from, path, r.ty, key_of(p, *n, ""), sub, i, &at);
                }
            }
        }
    }

    /// `key { sub }` on `t` at `path` must be selected by one of `from`.
    #[allow(clippy::too_many_arguments)]
    fn need(
        &mut self,
        from: &[u32],
        path: u32,
        t: TypeId,
        key: &'a str,
        sub: &super::schema::KeySel,
        fetch: usize,
        at: &str,
    ) {
        let p = self.p;
        // or under one of its aliases per type (`Plan::apart_tags`)
        let alts: Vec<String> = p
            .apart_tags
            .iter()
            .filter(|x| p.s.names.name(x.0) == key)
            .map(|x| super::plan::req_alias(key, "", x.1))
            .collect();
        let has = |t: TypeId| {
            std::iter::once(key)
                .chain(alts.iter().map(|a| a.as_str()))
                .any(|k| {
                    self.planned
                        .get(&(path, t, k))
                        .is_some_and(|v| v.iter().any(|f| from.contains(f)))
                })
        };
        // an interface's key: selected on the interface object, or on every object there
        let ok = has(t) || (!p.s.is_object(t) && p.s.ty(t).possible.iter().any(|&(x, _)| has(x)));
        if !ok {
            self.errors.push(format!(
                "key: fetch {fetch} needs {}.{key} from fetch {from:?} at {at}",
                p.s.type_name(t)
            ));
            return;
        }
        if sub.fields.is_empty() {
            return;
        }
        let name = key
            .rsplit_once('_')
            .filter(|(n, h)| h.len() == 8 && p.s.names.get(n).is_some())
            .map_or(key, |(n, _)| n);
        let Some(f) = p.s.field(t, p.s.names.get(name).unwrap_or(NONE)) else {
            return;
        };
        let cp = self.path(path, key);
        let r = p.s.fields[f as usize].ret;
        for (i, (n, s2)) in sub.fields.iter().enumerate() {
            self.need(
                from,
                cp,
                r,
                key_of(p, *n, sub.fargs.get(i).map_or("", |a| a.as_str())),
                s2,
                fetch,
                at,
            );
        }
    }

    /// A field with @requires must sit right at an entity fetch root, its
    /// required fields must be in that fetch's representation, and they must
    /// come from the parent or a fetch it waits for.
    fn requires_side(&mut self) {
        let p = self.p;
        let uses = std::mem::take(&mut self.req_uses);
        for (fi, path, o, f, top) in uses {
            let x = &p.fetches[fi as usize];
            let what = format!(
                "{}.{}",
                p.s.type_name(o),
                p.s.names.name(p.s.fields[f as usize].name)
            );
            if p.s.ctx_args.contains_key(&(f, x.sg)) {
                self.context_side(fi, f, &what);
                if p.s.requires[&(f, x.sg)].fields.is_empty() {
                    continue;
                }
            }
            if !top {
                self.errors.push(format!(
                    "requires: {what} resolved in fetch {fi} away from an entity root"
                ));
                continue;
            }
            let in_rep = x
                .reps
                .iter()
                .any(|r| r.ty == o && r.requiring_fields.contains(&f));
            if !in_rep {
                self.errors.push(format!("requires: fetch {fi} resolves {what} without its required fields in the representation"));
                continue;
            }
            let mut from = vec![x.parent];
            from.extend(&x.extra_dependencies);
            let at = super::print::path_string(p, x.path);
            let sel = &p.s.requires[&(f, x.sg)];
            for (i, (n, sub)) in sel.fields.iter().enumerate() {
                self.need(
                    &from,
                    path,
                    o,
                    key_of(p, *n, &sel.fargs[i]),
                    sub,
                    fi as usize,
                    &at,
                );
            }
        }
    }

    /// Every @fromContext argument of `f` in fetch `fi` reads from an
    /// ancestor, and what it reads there comes from a fetch that runs first.
    fn context_side(&mut self, fi: u32, f: u32, what: &str) {
        let p = self.p;
        let x = &p.fetches[fi as usize];
        // everything `fi` waits for, directly or not
        let mut before: Vec<u32> = Vec::new();
        let mut todo = vec![fi];
        while let Some(g) = todo.pop() {
            let y = &p.fetches[g as usize];
            for d in std::iter::once(y.parent).chain(y.extra_dependencies.iter().copied()) {
                if d != NONE && !before.contains(&d) {
                    before.push(d);
                    todo.push(d);
                }
            }
        }
        for (j, a) in p.s.ctx_args[&(f, x.sg)].iter().enumerate() {
            let Some(&(_, _, anc)) = x.ctx.iter().find(|c| c.0 == f && c.1 == j as u32) else {
                self.errors.push(format!(
                    "context: fetch {fi} resolves {what} with no ancestor for argument {}",
                    a.name
                ));
                continue;
            };
            let path = self.plan_path(anc);
            let t = p.path_type(anc);
            let at = super::print::path_string(p, anc);
            for (i, (n, sub)) in a.sel.fields.iter().enumerate() {
                self.need(
                    &before,
                    path,
                    t,
                    key_of(p, *n, &a.sel.fargs[i]),
                    sub,
                    fi as usize,
                    &at,
                );
            }
            for (tn, sel) in &a.sel.on {
                let Some(&o) = p.s.type_of_name.get(tn) else {
                    continue;
                };
                // only objects that can be there
                if o != t && !p.s.possible_all(t).contains(&o) {
                    continue;
                }
                for (i, (n, sub)) in sel.fields.iter().enumerate() {
                    self.need(
                        &before,
                        path,
                        o,
                        key_of(p, *n, &sel.fargs[i]),
                        sub,
                        fi as usize,
                        &at,
                    );
                }
            }
        }
    }

    fn wave_side(&mut self) {
        let p = self.p;
        for (i, x) in p.fetches.iter().enumerate() {
            if !x.is_entity() {
                continue;
            }
            for &d in x.extra_dependencies.iter().chain([x.parent].iter()) {
                if p.fetches[d as usize].wave >= x.wave {
                    self.errors.push(format!(
                        "wave: fetch {i} (wave {}) doesn't run after fetch {d}",
                        x.wave
                    ));
                }
            }
        }
    }

    fn client(&mut self, set: u32, path: u32, types: &[TypeId], parents: &[TypeId]) {
        let (p, s, op) = (self.p, self.p.s, self.p.op);
        for &sel in op.set(set) {
            match sel {
                Sel::Inline(iid) => {
                    let inl = &op.inlines[iid as usize];
                    let ts = match inl.cond {
                        Some(c) => self.filter(types, op.text(c)),
                        None => types.to_vec(),
                    };
                    self.client(inl.set, path, &ts, parents);
                }
                Sel::Spread(sid) => {
                    let fr = &op.frags[op.spreads[sid as usize].frag as usize];
                    let ts = self.filter(types, op.text(fr.cond));
                    self.client(fr.set, path, &ts, parents);
                }
                // left out on purpose, the client gets it as null
                Sel::Field(fid) if op.masked(fid) => {}
                Sel::Field(fid) => {
                    let f = &op.fields[fid as usize];
                    let key = op.text(f.alias.unwrap_or(f.name_span));
                    let mut child_types = Vec::new();
                    let mut covered = Vec::new();
                    for &o in types {
                        if !self.covered(path, o, key, f.name, parents) {
                            continue;
                        }
                        covered.push(o);
                        if f.name == s.typename {
                            continue;
                        }
                        let Some(fd) = s.field(o, f.name) else {
                            continue;
                        };
                        child_types.extend(s.possible_all(s.fields[fd as usize].ret));
                    }
                    if f.set == NONE || child_types.is_empty() {
                        continue;
                    }
                    child_types.sort_unstable();
                    child_types.dedup();
                    let cp = self.path(path, key);
                    self.client(f.set, cp, &child_types, &covered);
                }
            }
        }
        let _ = p;
    }

    /// True when the field is fetched (so its children are worth checking).
    fn covered(
        &mut self,
        path: u32,
        o: TypeId,
        key: &'a str,
        name: u32,
        parents: &[TypeId],
    ) -> bool {
        let s = self.p.s;
        if self.planned.contains_key(&(path, o, key))
            && (name == s.typename || self.resolved.contains_key(&(path, o, key)))
        {
            return true;
        }
        if path == 0 && name == s.typename {
            return false; // the gateway answers it itself
        }
        if path == 0 {
            self.errors
                .push(format!("coverage: root field {key} not fetched"));
            return false;
        }
        // Can `o` show up here at all? Only if a subgraph that produced the parent returns it.
        let mut prods = Vec::new();
        for p in parents {
            prods.extend(
                self.producers
                    .get(&(path, *p))
                    .into_iter()
                    .flatten()
                    .copied(),
            );
        }
        let reachable = prods
            .iter()
            .any(|&(g, r)| r == o || s.ty(r).possible.binary_search(&(o, g)).is_ok());
        if reachable {
            let names: Vec<&str> = prods.iter().map(|&(g, _)| s.sg_names[g as usize]).collect();
            let had: Vec<&str> = self
                .planned
                .get(&(path, o, key))
                .map(|v| {
                    v.iter()
                        .map(|&x| s.sg_names[self.p.fetches[x as usize].sg as usize])
                        .collect()
                })
                .unwrap_or_default();
            self.errors.push(format!(
                "coverage: {}.{key} dropped at {} (parent from {names:?}, selected by {had:?})",
                s.type_name(o),
                self.path_text(path)
            ));
        }
        false
    }

    fn path_text(&self, path: u32) -> String {
        let mut segs = Vec::new();
        let mut cur = path;
        while cur != 0 {
            let Some((&(parent, k), _)) = self.paths.iter().find(|(_, &v)| v == cur) else {
                break;
            };
            segs.push(k);
            cur = parent;
        }
        segs.reverse();
        segs.join(".")
    }
}

/// Response key a planner-added field gets: its name, or an alias with arguments.
fn key_of<'a>(p: &'a Plan<'a, 'a>, n: u32, args: &str) -> &'a str {
    if args.is_empty() && !p.is_alias(n) {
        return p.s.names.name(n);
    }
    Box::leak(p.added_key(n, args).into_boxed_str())
}

/// `{}` outside of arguments (an empty input object `arg:{}` is fine).
fn has_empty_selection(text: &str) -> bool {
    let mut depth = 0i32;
    let b = text.as_bytes();
    for i in 0..b.len() {
        match b[i] {
            b'(' => depth += 1,
            b')' => depth -= 1,
            b'{' if depth == 0 && b.get(i + 1) == Some(&b'}') => return true,
            _ => {}
        }
    }
    false
}
