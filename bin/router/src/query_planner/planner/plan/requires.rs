//! @requires and keys: who provides a required field, and the key selections entity fetches need.

use super::*;

/// What `providers_of` is in the middle of, further up
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Visit {
    /// getting what a field of this subgraph requires
    Field(u32, SubgraphId),
    /// getting the key fields to hop to this subgraph
    Hop(SubgraphId),
}

impl Visit {
    fn hop(&self) -> Option<SubgraphId> {
        match *self {
            Visit::Hop(sg) => Some(sg),
            Visit::Field(..) => None,
        }
    }
}

impl<'s, 'o> Planner<'s, 'o> {
    /// Who provides required field `n` of `o` to a fetch whose parent is in
    /// `from`: Ok(None) when `from` has it, else (owner, key).
    /// `sub`: what's required below the field; when `from` has the field but
    /// not all of that, the field is fetched again (from `from` too) so the
    /// rest can be fetched below it (`req_field`).
    pub(super) fn provider(
        &self,
        o: TypeId,
        n: u32,
        sub: &KeySel,
        from: SubgraphId,
    ) -> Result<Option<(SubgraphId, u32)>, ()> {
        self.provider_in(o, n, sub, from, &mut Vec::new())
    }

    /// `provider`, with the owners already being hopped to (`seen`): an
    /// owner `from` can't key directly may still be keyed by a hop key,
    /// whose fields come from other providers first (`providers_of`).
    pub(super) fn provider_in(
        &self,
        o: TypeId,
        n: u32,
        sub: &KeySel,
        from: SubgraphId,
        seen: &mut Vec<SubgraphId>,
    ) -> Result<Option<(SubgraphId, u32)>, ()> {
        let s = self.s;
        let f = s.field(o, n).ok_or(())?;
        let ret = s.fields[f as usize].ret;
        // with its own @requires here it's fetched like any other provider:
        // through an entity call with those fields first
        let here = s.owns(f, from)
            && !self.plan.has_req(f, from)
            && !self.reads_ctx(f, from)
            && self.objects_have(o, n, from);
        if here
            && (sub.fields.is_empty() && sub.on.is_empty() || self.key_selectable(ret, sub, from))
        {
            return Ok(None);
        }
        // owned here: what's below comes by hops from the parent fetch
        // (`below_parent`)
        if here && self.reachable(ret, sub, from) {
            return Ok(None);
        }
        // owned here but external on some objects: those hop from the parent
        // by their own keys (`req_split`)
        if s.owns(f, from)
            && !self.plan.has_req(f, from)
            && !here
            && self.split_ok(o, n, from)
            && (sub.fields.is_empty() && sub.on.is_empty() || self.reachable(ret, sub, from))
        {
            return Ok(None);
        }
        // an owner that has what's required below the field, else any
        let below = |h: SubgraphId| {
            sub.fields.is_empty() && sub.on.is_empty()
                || self.key_selectable(ret, sub, h)
                || self.reachable(ret, sub, h)
        };
        let keyed = |h: SubgraphId| self.key_for(o, h, from).map(|k| (h, k));
        if let Some(p) = s
            .owners(f)
            .iter()
            .filter(|&&h| below(h))
            .find_map(|&h| keyed(h))
            .or_else(|| s.owners(f).iter().find_map(|&h| keyed(h)))
        {
            return Ok(Some(p));
        }
        // resolved only by an interface object: keyed as the interface there
        // (the key is the interface's, see `prov_ty`)
        if s.owners(f).is_empty() {
            let (i, fi) = self.via_iobj(o, n).ok_or(())?;
            return s
                .owners(fi)
                .iter()
                .filter(|&&h| s.is_iobj(i, h))
                .find_map(|&h| self.key_for(i, h, from).map(|k| Some((h, k))))
                .ok_or(());
        }
        if !s.is_object(o) {
            return Err(());
        }
        // an owner with its own @requires is fine: `providers_of` fetches those first
        for &h in s.owners(f) {
            if seen.contains(&h) {
                continue;
            }
            seen.push(h);
            // not a key that needs `n` itself
            let k = self.hop_key_in(o, o, &[h], from, n, seen);
            seen.pop();
            if k.is_some() {
                return Ok(k);
            }
        }
        Err(())
    }

    /// Another owner as good as `p` with a fetch here already: the provider
    /// rides along with it instead of a request of its own.
    fn provider_here(
        &mut self,
        c: SelectionContext,
        o: TypeId,
        n: u32,
        sub: &KeySel,
        rel: u32,
        p: (SubgraphId, u32),
    ) -> (SubgraphId, u32) {
        let s = self.s;
        let path = self.fetch_path(rel);
        if self.fetch_memo.contains_key(&(p.0, path, c.fetch, 0)) {
            return p;
        }
        let Some(f) = s.field(o, n) else { return p };
        if s.owners(f).len() < 2 {
            return p;
        }
        let ret = s.fields[f as usize].ret;
        let below = |h: SubgraphId| {
            sub.fields.is_empty() && sub.on.is_empty()
                || self.key_selectable(ret, sub, h)
                || self.reachable(ret, sub, h)
        };
        s.owners(f)
            .iter()
            .filter(|&&h| {
                h != p.0
                    && !self.plan.has_req(f, h)
                    && self.fetch_memo.contains_key(&(h, path, c.fetch, 0))
                    && below(h)
            })
            .find_map(|&h| self.key_for(o, h, c.sg).map(|k| (h, k)))
            .unwrap_or(p)
    }

    /// The type a provider of field `n` of `o` is keyed and fetched as: the
    /// interface when only an interface object resolves it (`provider_in`).
    fn prov_ty(&self, o: TypeId, n: u32) -> (TypeId, u32) {
        let f = self.s.field(o, n).unwrap();
        if !self.s.owners(f).is_empty() {
            return (o, f);
        }
        self.via_iobj(o, n).unwrap_or((o, f))
    }

    /// Do all of abstract `o`'s objects in `sg` resolve field `n` there too
    /// (none has it external)? Always for an object type.
    fn objects_have(&self, o: TypeId, n: u32, sg: SubgraphId) -> bool {
        let s = self.s;
        if s.is_object(o) {
            return true;
        }
        s.ty(o)
            .possible
            .iter()
            .filter(|&&(_, g)| g == sg)
            .all(|&(x, _)| {
                s.field(x, n)
                    .is_some_and(|f| s.owns(f, sg) && !self.plan.has_req(f, sg))
            })
    }

    /// Abstract `o`: every object in `sg` has `n` there, or can be keyed to
    /// an owner of it.
    fn split_ok(&self, o: TypeId, n: u32, sg: SubgraphId) -> bool {
        let s = self.s;
        !s.is_object(o)
            && s.ty(o)
                .possible
                .iter()
                .filter(|&&(_, g)| g == sg)
                .all(|&(x, _)| {
                    s.field(x, n).is_some_and(|f| {
                        (s.owns(f, sg) && !self.plan.has_req(f, sg))
                            || s.owners(f).iter().any(|&g| {
                                !self.plan.has_req(f, g) && self.key_for(x, g, sg).is_some()
                            })
                    })
                })
    }

    /// A key of object `t` in one of `owners` whose fields `sg` has, or gets
    /// from an owner it can key directly: one hop.
    fn find_key_within_one_hop(
        &self,
        t: TypeId,
        owners: &[SubgraphId],
        sg: SubgraphId,
    ) -> Option<(SubgraphId, u32)> {
        let s = self.s;
        owners.iter().find_map(|&g| {
            let i = s.ty(t).keys.iter().position(|k| {
                k.sg == g
                    && k.resolvable
                    && k.sel.plain()
                    && k.sel.fields.iter().all(|(n, _)| {
                        let Some(f) = s.field(t, *n) else {
                            return false;
                        };
                        s.owns(f, sg)
                            || s.owners(f).iter().any(|&h| {
                                !self.plan.has_req(f, h) && self.key_for(t, h, sg).is_some()
                            })
                    })
            })?;
            Some((g, i as u32))
        })
    }

    /// Can `sel` on `t` be fetched starting in `sg`, hopping through keys?
    pub(super) fn reachable(&self, t: TypeId, sel: &KeySel, sg: SubgraphId) -> bool {
        let s = self.s;
        sel.fields
            .iter()
            .all(|(n, sub)| self.field_reachable(t, *n, sub, sg))
            && sel.on.iter().all(|(tn, sub)| {
                s.type_of_name
                    .get(tn)
                    .is_some_and(|&u| self.reachable(u, sub, sg))
            })
    }

    /// `reachable` for one field `n { sub }` on `t`.
    fn field_reachable(&self, t: TypeId, n: u32, sub: &KeySel, sg: SubgraphId) -> bool {
        let s = self.s;
        if n == s.typename {
            return true;
        }
        let Some(f) = s.field(t, n) else {
            return false;
        };
        let ret = s.fields[f as usize].ret;
        let trivial = sub.fields.is_empty() && sub.on.is_empty();
        if s.owns(f, sg) && !self.reads_ctx(f, sg) {
            return trivial || self.reachable(ret, sub, sg);
        }
        // abstract: only to an interface object, which takes the interface
        let keyed = (s.is_object(t) || s.owners(f).iter().any(|&g| s.is_iobj(t, g)))
            && s.owners(f).iter().any(|&g| {
                self.key_for(t, g, sg).is_some() && (trivial || self.reachable(ret, sub, g))
            });
        if keyed {
            return true;
        }
        if s.is_object(t) {
            return self
                .find_key_within_one_hop(t, s.owners(f), sg)
                .is_some_and(|(g, _)| trivial || self.reachable(ret, sub, g));
        }
        // else each of its objects here, by its own keys (`req_split`)
        s.ty(t)
            .possible
            .iter()
            .filter(|&&(_, g)| g == sg)
            .all(|&(x, _)| self.field_reachable(x, n, sub, sg))
    }

    /// The fetch for a field with @requires: its required fields come from the
    /// parent (added there by finish_pending) or from their owners first; the
    /// fetch waits for those and carries them in the representation.
    pub(super) fn requires_fetch(&mut self, c: SelectionContext, e: &Escape) -> u32 {
        let s = self.s;
        let fd = s
            .field(e.ty, self.op.fields[e.field.field_id() as usize].name)
            .unwrap();
        let mut seen = vec![Visit::Field(fd, e.sg)];
        let outer = self.apart_owner;
        if e.pend != NONE && !e.multi {
            let p = self.pends[e.pend as usize];
            self.req.at = if p.node_ty == p.o {
                p.node
            } else {
                self.get_or_append_child(p.node, SelectionKind::On(p.o))
            };
            self.req.prov = p.prov;
            self.apart_owner = p.node;
        }
        self.req.conds = e.conds;
        self.req.dirs = self.op.fields[e.field.field_id() as usize].dirs;
        let mut deps = self.providers(c, e.ty, e.rel, fd, e.sg, &mut seen);
        self.req.clear_parent();
        self.below_parent(c, e, &s.requires[&(fd, e.sg)], &mut deps);
        self.apart_owner = outer;
        self.req = ReqSite::default();
        if e.hop {
            // keyed by a hop key: its fields from their providers too
            let sel = &s.ty(e.ty).keys[e.key as usize].sel;
            let ft = if e.at != NONE { e.at } else { e.ty };
            let more = self.providers_of(c, ft, e.rel, sel, &mut Vec::new());
            deps.extend(more);
            self.below_parent(c, e, sel, &mut deps);
        }
        // all it needs comes from the parent fetch: it can go with the plain
        // fields here, not wait with requires fields that need later fetches
        let plain = !e.hop && deps.iter().all(|&d| d == c.fetch);
        let rf = self.req_fetch(e.sg, e.rel, c.fetch, e.ty, fd, &deps, plain);
        self.add_deps(rf, deps);
        self.add_rep(rf, e.ty, e.key, fd, e.at);
        if !s.ctx_args.is_empty() && s.ctx_args.contains_key(&(fd, e.sg)) {
            self.ctx_link(c, e, fd, rf);
        }
        rf
    }

    /// Would `fd`'s required fields need another value under the same name
    /// than what `f`'s representation of `ty` already carries?
    fn rep_clash(&self, f: u32, ty: TypeId, fd: u32) -> bool {
        let x = &self.plan.fetches[f as usize];
        let Some(r) = x.reps.iter().find(|r| r.ty == ty) else {
            return false;
        };
        let mine = &self.s.requires[&(fd, x.sg)];
        r.requiring_fields
            .iter()
            .any(|&q| q != fd && sels_clash(&self.s.requires[&(q, x.sg)], mine))
    }

    /// The entity fetch in `g` at `rel` below `parent` for field `fd` of `ty` with
    /// @requires, waiting on `deps`: with the plain fields when the parent has all
    /// it needs (`plain`), else with the other requires fields there.
    #[allow(clippy::too_many_arguments)]
    fn req_fetch(
        &mut self,
        g: SubgraphId,
        rel: u32,
        parent: u32,
        ty: TypeId,
        fd: u32,
        deps: &[u32],
        plain: bool,
    ) -> u32 {
        let mut v: u32 = 0;
        loop {
            let rf = self.entity_fetch_v(
                g,
                rel,
                parent,
                !plain || v > 0,
                if plain { v.saturating_sub(1) } else { v },
            );
            // one representation per object: fields that need the same field with
            // other arguments go apart, and never the fetch of one of its own
            // providers (it'd wait on itself)
            if !self.rep_clash(rf, ty, fd) && !deps.contains(&rf) {
                return rf;
            }
            v += 1;
        }
    }

    pub(super) fn add_deps(&mut self, f: u32, deps: Vec<u32>) {
        for d in deps {
            if d != f
                && !self.plan.fetches[f as usize]
                    .extra_dependencies
                    .contains(&d)
            {
                self.plan.fetches[f as usize].extra_dependencies.push(d);
            }
        }
    }

    /// Reports required field sets the planner can't fetch.
    pub(super) fn check_required(&mut self, o: TypeId, fd: u32, g: SubgraphId, from: SubgraphId) {
        let s = self.s;
        let sel = &s.requires[&(fd, g)];
        for (n, sub) in &sel.fields {
            if self.provider(o, *n, sub, from).is_err() {
                self.record_issue(IssueKind::UnprovidableRequires, o, *n);
            }
        }
    }

    /// Fetches that provide the fields `fd` in `g` requires and the parent
    /// doesn't have. A provided field can have @requires of its own: then its
    /// fetch is a requires fetch too, waiting for its own providers.
    fn providers(
        &mut self,
        c: SelectionContext,
        ty: TypeId,
        rel: u32,
        fd: u32,
        g: SubgraphId,
        seen: &mut Vec<Visit>,
    ) -> Vec<u32> {
        self.providers_of(c, ty, rel, &self.s.requires[&(fd, g)], seen)
    }

    /// Fields of `sel` the parent fetch has, whose own fields it doesn't
    /// all have: those come from hops below the parent's selection.
    fn below_parent(&mut self, c: SelectionContext, e: &Escape, sel: &KeySel, deps: &mut Vec<u32>) {
        // planned right in a fetch (a deferred root field in the primary's fetch): the keys
        // wait in `pending`, not `pends`
        let p = if e.pend != NONE {
            Some(self.pends[e.pend as usize])
        } else if e.req {
            let fd = self
                .s
                .field(e.ty, self.op.fields[e.field.field_id() as usize].name);
            let fd = fd.unwrap_or(NONE);
            let found = self
                .pending
                .iter()
                .rev()
                .find(|p| p.req == fd && p.target == e.sg);
            found.copied()
        } else {
            None
        };
        let target = p.map(|p| {
            if p.node_ty == p.o {
                p.node
            } else {
                self.get_or_append_child(p.node, SelectionKind::On(p.o))
            }
        });
        // under the field's own `@include`/`@skip`, like its providers: nothing's fetched for
        // it when it's off. Not when the parent fetches those fields anyway, as written
        // with no alias, arguments or condition of their own
        let dirs = cond_dirs(self.op, self.req.dirs);
        let target = match target {
            Some(t)
                if !dirs.is_empty()
                    && !sel.fields.iter().any(|(n, _)| self.selected_plain(t, *n)) =>
            {
                Some(
                    dirs.into_iter()
                        .fold(t, |node, span| self.find_cond(node, span)),
                )
            }
            t => t,
        };
        self.below_parent_at(c, e.ty, e.at, e.rel, target, sel, deps);
    }

    /// `below_parent` for fields of `sel` on `ty` (`at`: an object at the
    /// position) selected under `target` in the parent.
    #[allow(clippy::too_many_arguments)]
    fn below_parent_at(
        &mut self,
        c: SelectionContext,
        ty: TypeId,
        at: TypeId,
        rel: u32,
        target: Option<u32>,
        sel: &KeySel,
        deps: &mut Vec<u32>,
    ) {
        let s = self.s;
        // an object at the position (an interface object's entity): only it splits
        let t = if at != NONE && s.is_object(at) {
            at
        } else {
            ty
        };
        for (i, (n, sub)) in sel.fields.iter().enumerate() {
            let Some(f) = s.field(ty, *n) else { continue };
            let split = !self.objects_have(t, *n, c.sg);
            if !s.owns(f, c.sg)
                || !split
                    && ((sub.fields.is_empty() && sub.on.is_empty())
                        || self.key_selectable(s.fields[f as usize].ret, sub, c.sg))
            {
                continue;
            }
            if self.provider(ty, *n, sub, c.sg) != Ok(None) {
                continue; // fetched again by a provider, hops from there
            }
            let Some(target) = target else {
                self.record_issue(IssueKind::UnprovidableRequires, ty, *n);
                continue;
            };
            self.req_field(c.fetch, c.sg, target, rel, ty, *n, &sel.fargs[i], sub, deps);
        }
        // a fragment that always applies here (`... on Order` on an Order) is just more fields
        for (tn, sub) in &sel.on {
            let Some(&u) = s.type_of_name.get(tn) else {
                continue;
            };
            if u == ty || s.is_object(ty) && s.possible_all(u).contains(&ty) {
                self.below_parent_at(c, ty, at, rel, target, sub, deps);
            }
        }
    }

    /// The fetch for a key whose fields come from other subgraphs first.
    pub(super) fn hop_fetch(&mut self, c: SelectionContext, e: &Escape) -> u32 {
        let sel = &self.s.ty(e.ty).keys[e.key as usize].sel;
        // an interface object's key: its fields come for the object here
        let ft = if e.at != NONE { e.at } else { e.ty };
        let mut deps = self.providers_of(c, ft, e.rel, sel, &mut Vec::new());
        self.below_parent(c, e, sel, &mut deps);
        let rf = self.entity_fetch(e.sg, e.rel, c.fetch, true);
        self.add_deps(rf, deps);
        self.add_rep(rf, e.ty, e.key, NONE, e.at);
        rf
    }

    pub(super) fn providers_of(
        &mut self,
        c: SelectionContext,
        ty: TypeId,
        rel: u32,
        sel: &'s KeySel,
        seen: &mut Vec<Visit>,
    ) -> Vec<u32> {
        let s = self.s;
        let mut deps = Vec::new();
        for (i, (n, sub)) in sel.fields.iter().enumerate() {
            // owners being hopped to further up aren't picked again
            let mut hopping: Vec<SubgraphId> = seen.iter().filter_map(|v| v.hop()).collect();
            let Ok(Some((h, k))) = self.provider_in(ty, *n, sub, c.sg, &mut hopping) else {
                continue;
            };
            if self.req.at != NONE
                && sel.fargs[i].is_empty()
                && (sub.fields.is_empty()
                    && sub.on.is_empty()
                    && self.selected_plain(self.req.at, *n)
                    || self
                        .provided(self.req.prov, ty, *n)
                        .is_some_and(|k| covers(k, sub)))
            {
                continue; // the parent has it (through @provides)
            }
            let (h, k) = self.provider_here(c, ty, *n, sub, rel, (h, k));
            // through an interface object: sent for this object only
            let obj = if s.is_object(ty) { ty } else { NONE };
            let (ty, nfd) = self.prov_ty(ty, *n);
            let chained = self.plan.has_req(nfd, h);
            if chained && seen.contains(&Visit::Field(nfd, h)) {
                self.record_issue(IssueKind::RequiresLoop, ty, *n);
                continue;
            }
            // keyed by a hop key: its fields come from their providers first
            let hop = !self.key_selectable(ty, &s.ty(ty).keys[k as usize].sel, c.sg);
            // its own requirements first: they pick the fetch it goes in
            let mut more = Vec::new();
            if chained {
                self.check_required(ty, nfd, h, c.sg);
                seen.push(Visit::Field(nfd, h));
                more = self.providers(c, ty, rel, nfd, h, seen);
                seen.pop();
                // and what the parent has of them, with the rest below hopped from there
                if self.req.at != NONE {
                    let at = self.req.at;
                    let rsel = &s.requires[&(nfd, h)];
                    self.below_parent_at(c, ty, NONE, rel, Some(at), rsel, &mut more);
                }
            }
            let hf = if chained && !hop {
                let plain = more.iter().all(|&d| d == c.fetch);
                self.req_fetch(h, rel, c.fetch, ty, nfd, &more, plain)
            } else {
                self.entity_fetch(h, rel, c.fetch, chained || hop)
            };
            if hop {
                seen.push(Visit::Hop(h));
                let ksel = &s.ty(ty).keys[k as usize].sel;
                let mut more = self.providers_of(c, ty, rel, ksel, seen);
                seen.pop();
                // and what's below the parent's key fields, hopped from there
                if self.req.at != NONE {
                    let at = self.req.at;
                    self.below_parent_at(c, ty, NONE, rel, Some(at), ksel, &mut more);
                }
                self.add_deps(hf, more);
            }
            if chained {
                self.add_deps(hf, more);
                self.add_rep(hf, ty, k, nfd, obj);
            } else {
                self.add_rep(hf, ty, k, NONE, obj);
            }
            // a required field with @fromContext arguments: their values come along too
            if self.reads_ctx(nfd, h) {
                self.ctx_link_at(c.fetch, rel, h, ty, nfd, hf);
            }
            let on = self
                .get_or_append_child(self.plan.fetches[hf as usize].root, SelectionKind::On(ty));
            let on = self.under_req_conds(on);
            // the provider fetch resolves it (its own requirements come in the representation)
            if !self.req_split(hf, h, on, rel, ty, *n, &sel.fargs[i], sub, &mut deps) {
                self.req_here(hf, h, on, rel, nfd, *n, &sel.fargs[i], sub, &mut deps);
            }
            deps.push(hf);
        }
        for (tn, sub) in &sel.on {
            let Some(&t) = s.type_of_name.get(tn) else {
                continue;
            };
            let on = if t == ty || s.is_object(ty) && s.possible_all(t).contains(&ty) {
                ty
            } else if !s.is_object(ty) && s.possible_all(ty).contains(&t) {
                t
            } else {
                continue;
            };
            let more = self.providers_of(c, on, rel, sub, seen);
            deps.extend(more);
        }
        deps
    }

    /// Required field `n(args) { sub }` on `t` selected under `node` in fetch
    /// `f` (subgraph `sg`, at `path`): what `sg` doesn't own below it comes
    /// from entity fetches at the nested path, added to `extra_dependencies`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn req_field(
        &mut self,
        f: u32,
        sg: SubgraphId,
        node: u32,
        path: u32,
        t: TypeId,
        n: u32,
        args: &str,
        sub: &KeySel,
        deps: &mut Vec<u32>,
    ) {
        let s = self.s;
        let Some(fd) = s.field(t, n) else { return };
        if self.req_split(f, sg, node, path, t, n, args, sub, deps) {
            return;
        }
        // owned with its own @requires or @fromContext arguments: fetched like it's not here
        if !s.owns(fd, sg) || self.plan.has_req(fd, sg) || self.reads_ctx(fd, sg) {
            if f == NONE && !self.sel_keys {
                return; // selecting only, the hops come later
            }
            // not here: hop to an owner keyed from here (resolved only by an
            // interface object: to that, as the interface, for this object only)
            let obj = if s.is_object(t) { t } else { NONE };
            let (t, fd) = if s.owners(fd).is_empty() {
                self.via_iobj(t, n).unwrap_or((t, fd))
            } else {
                (t, fd)
            };
            let hop = if s.is_object(t) || s.owners(fd).iter().any(|&g| s.is_iobj(t, g)) {
                s.owners(fd)
                    .iter()
                    .find_map(|&g| self.key_for(t, g, sg).map(|k| (g, k)))
            } else {
                None
            };
            if hop.is_none() && s.is_object(t) {
                if let Some((g, k)) = self.find_key_within_one_hop(t, s.owners(fd), sg) {
                    return self.req_hop(f, sg, node, path, t, fd, n, args, sub, deps, g, k);
                }
            }
            let Some((g, k)) = hop else {
                if f != NONE {
                    self.record_issue(IssueKind::UnprovidableRequires, t, n);
                }
                return;
            };
            self.ensure(node, s.typename, &KeySel::default());
            for (kn, ks) in &s.ty(t).keys[k as usize].sel.fields {
                self.ensure(node, *kn, ks);
            }
            let Some(ef) = self.owner_fetch(f, sg, node, path, t, fd, g, k, obj, false) else {
                return; // selecting only, the hops come later
            };
            let on =
                self.get_or_append_child(self.plan.fetches[ef as usize].root, SelectionKind::On(t));
            let on = self.under_req_conds(on);
            self.req_here(ef, g, on, path, fd, n, args, sub, deps);
            deps.push(ef);
            return;
        }
        self.req_here(f, sg, node, path, fd, n, args, sub, deps);
    }

    /// The fetch in owner `g` (keyed by `k`) that resolves required `fd` of `t` for fetch `f`
    /// in `sg`. What `g` requires for it goes in the representation too, even when the parent
    /// has it already, and its @fromContext arguments get linked. None while only selecting.
    #[allow(clippy::too_many_arguments)]
    fn owner_fetch(
        &mut self,
        f: u32,
        sg: SubgraphId,
        node: u32,
        path: u32,
        t: TypeId,
        fd: u32,
        g: SubgraphId,
        k: u32,
        obj: TypeId,
        hop: bool,
    ) -> Option<u32> {
        let chained = self.plan.has_req(fd, g);
        if chained {
            self.select_required(node, t, fd, g, sg, 1);
        }
        if f == NONE {
            return None;
        }
        let ef = if chained {
            // its own required fields first: their providers, then a fetch whose
            // representation doesn't clash with theirs (see `req_fetch`)
            self.check_required(t, fd, g, sg);
            let c = SelectionContext::new(sg, f, node, t, path);
            let more = self.providers(c, t, path, fd, g, &mut vec![Visit::Field(fd, g)]);
            let ef = self.req_fetch(g, path, f, t, fd, &more, false);
            self.add_deps(ef, more);
            ef
        } else {
            self.entity_fetch(g, path, f, hop)
        };
        self.add_rep(ef, t, k, if chained { fd } else { NONE }, obj);
        if self.reads_ctx(fd, g) {
            self.ctx_link_at(f, path, g, t, fd, ef);
        }
        Some(ef)
    }

    /// `req_field` through a key `sg` doesn't have (`find_key_within_one_hop`): its fields
    /// come first, from where they're owned.
    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn req_hop(
        &mut self,
        f: u32,
        sg: SubgraphId,
        node: u32,
        path: u32,
        t: TypeId,
        fd: u32,
        n: u32,
        args: &str,
        sub: &KeySel,
        deps: &mut Vec<u32>,
        g: SubgraphId,
        k: u32,
    ) {
        let s = self.s;
        self.ensure(node, s.typename, &KeySel::default());
        let mut kdeps = Vec::new();
        for (kn, ks) in &s.ty(t).keys[k as usize].sel.fields {
            self.req_field(f, sg, node, path, t, *kn, "", ks, &mut kdeps);
        }
        // the owner's own @requires / @fromContext, like `req_field`
        let Some(ef) = self.owner_fetch(f, sg, node, path, t, fd, g, k, NONE, true) else {
            return; // selecting only, the hops come later
        };
        self.add_deps(ef, kdeps.clone());
        let on =
            self.get_or_append_child(self.plan.fetches[ef as usize].root, SelectionKind::On(t));
        let on = self.under_req_conds(on);
        self.req_here(ef, g, on, path, fd, n, args, sub, deps);
        deps.extend(kdeps);
        deps.push(ef);
    }

    /// Required field `n` on abstract `t` that some of its objects in `sg`
    /// don't resolve there (external on the object): selected per object,
    /// the others hop by their own keys (`req_field`). False: not needed.
    #[allow(clippy::too_many_arguments)]
    fn req_split(
        &mut self,
        f: u32,
        sg: SubgraphId,
        node: u32,
        path: u32,
        t: TypeId,
        n: u32,
        args: &str,
        sub: &KeySel,
        deps: &mut Vec<u32>,
    ) -> bool {
        let s = self.s;
        if s.is_object(t) {
            return false;
        }
        let (a, b) = self.possible_in(t, sg);
        let all = self.possible_pool[a as usize..b as usize].iter().all(|&o| {
            s.field(o, n)
                .is_some_and(|of| s.owns(of, sg) && !self.plan.has_req(of, sg))
        });
        if all {
            return false;
        }
        let objs: Vec<TypeId> = self.possible_pool[a as usize..b as usize].to_vec();
        self.ensure(node, s.typename, &KeySel::default());
        for o in objs {
            let on = self.get_or_append_child(node, SelectionKind::On(o));
            self.req_field(f, sg, on, path, o, n, args, sub, deps);
        }
        true
    }

    /// Required field `n` selected in `sg` (it resolves it there), and
    /// what's below it.
    #[allow(clippy::too_many_arguments)]
    fn req_here(
        &mut self,
        f: u32,
        sg: SubgraphId,
        node: u32,
        path: u32,
        fd: u32,
        n: u32,
        args: &str,
        sub: &KeySel,
        deps: &mut Vec<u32>,
    ) {
        let s = self.s;
        let leaf = sub.fields.is_empty() && sub.on.is_empty();
        let c = self.field_here(node, n, args, leaf);
        if leaf {
            return;
        }
        let fdef = &s.fields[fd as usize];
        let (ret, list) = (fdef.ret, fdef.list_depth());
        let cp = if f == NONE {
            NONE
        } else {
            let key = self.key_id(n, args);
            self.plan.paths.child(path, key, list, NONE)
        };
        self.req_sel(f, sg, c, cp, ret, sub, deps);
        // all of it comes from other subgraphs (keyed from another copy of the field):
        // `p {}` isn't valid
        if self.plan.nodes[c as usize].first_child == NONE {
            self.ensure(c, s.typename, &KeySel::default());
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn req_sel(
        &mut self,
        f: u32,
        sg: SubgraphId,
        node: u32,
        path: u32,
        t: TypeId,
        sel: &KeySel,
        deps: &mut Vec<u32>,
    ) {
        for (i, (m, sm)) in sel.fields.iter().enumerate() {
            self.req_field(f, sg, node, path, t, *m, &sel.fargs[i], sm, deps);
        }
        if sel.on.is_empty() {
            return;
        }
        self.ensure(node, self.s.typename, &KeySel::default());
        for (tn, s2) in &sel.on {
            let Some(&u) = self.s.type_of_name.get(tn) else {
                continue;
            };
            let on = self.get_or_append_child(node, SelectionKind::On(u));
            self.req_sel(f, sg, on, path, u, s2, deps);
        }
    }

    pub(super) fn possible_in(&mut self, t: TypeId, sg: SubgraphId) -> (u32, u32) {
        if let Some(&r) = self.possible.get(&(t, sg)) {
            return r;
        }
        let mut tmp = std::mem::take(&mut self.tmp);
        self.s.possible_in(t, sg, &mut tmp);
        let a = self.possible_pool.len() as u32;
        self.possible_pool.extend_from_slice(&tmp);
        self.tmp = tmp;
        let r = (a, self.possible_pool.len() as u32);
        self.possible.insert((t, sg), r);
        r
    }

    /// `key_for`, or a key whose fields a parent's @provides gives here.
    pub(super) fn key_here(&self, c: SelectionContext, o: TypeId, g: SubgraphId) -> Option<u32> {
        if let Some(k) = self.key_for(o, g, c.sg) {
            return Some(k);
        }
        if c.prov == NONE {
            return None;
        }
        let s = self.s;
        let keys = &s.ty(o).keys;
        let i = keys.iter().position(|k| {
            k.sg == g
                && k.resolvable
                && k.sel.fields.iter().all(|(n, sub)| {
                    let owned = s.field(o, *n).is_some_and(|f| {
                        s.owns(f, c.sg)
                            && (sub.fields.is_empty()
                                || self.key_selectable(s.fields[f as usize].ret, sub, c.sg))
                    });
                    owned || self.provided(c.prov, o, *n).is_some_and(|p| covers(p, sub))
                })
        })?;
        Some(i as u32)
    }

    /// A key of `o` in subgraph `g` that subgraph `from` can select.
    pub(super) fn key_for(&self, o: TypeId, g: SubgraphId, from: SubgraphId) -> Option<u32> {
        let keys = &self.s.ty(o).keys;
        let i = keys
            .iter()
            .position(|k| k.sg == g && k.resolvable && self.key_selectable(o, &k.sel, from))?;
        Some(i as u32)
    }

    pub(super) fn key_selectable(&self, t: TypeId, sel: &KeySel, from: SubgraphId) -> bool {
        let s = self.s;
        let fields = sel.fields.iter().all(|(n, sub)| {
            let Some(f) = s.field(t, *n) else {
                return false;
            };
            s.owns(f, from)
                && !self.reads_ctx(f, from)
                && ((sub.fields.is_empty() && sub.on.is_empty())
                    || self.key_selectable(s.fields[f as usize].ret, sub, from))
        });
        // `... on T { }` parts: the fields on T
        fields
            && sel.on.iter().all(|(tn, sub)| {
                s.type_of_name
                    .get(tn)
                    .is_some_and(|&u| self.key_selectable(u, sub, from))
            })
    }

    pub(super) fn finish_pending(&mut self, mark: usize) {
        while self.pending.len() > mark {
            let p = self.pending.pop().unwrap();
            self.add_keys(p);
        }
    }

    pub(super) fn add_keys(&mut self, p: PendingKeySelection) {
        let outer = std::mem::replace(&mut self.apart_owner, p.node);
        self.add_keys_in(p);
        self.apart_owner = outer;
    }

    fn add_keys_in(&mut self, p: PendingKeySelection) {
        let s = self.s;
        let mut target = if p.node_ty == p.o {
            p.node
        } else {
            self.get_or_append_child(p.node, SelectionKind::On(p.o))
        };
        if p.req != NONE {
            // for @requires: only fetched when the field that needs them is
            for sp in cond_dirs(self.op, p.dirs) {
                target = self.find_cond(target, sp);
            }
        }
        self.ensure(target, s.typename, &KeySel::default());
        let key = &s.ty(p.key_type).keys[p.key as usize].sel;
        if p.hop {
            // what's here, and keys of whoever has the rest
            self.select_sel(target, p.o, key, p.from, 0);
        } else {
            for (n, sub) in &key.fields {
                self.ensure(target, *n, sub);
            }
        }
        if p.req == NONE {
            return;
        }
        self.req.prov = p.prov;
        self.select_required(target, p.o, p.req, p.target, p.from, 0);
        self.req.prov = NONE;
    }

    /// Required fields: select them here, or the key of whoever provides them
    /// (and, when that one has @requires too, what it needs in turn).
    fn select_required(
        &mut self,
        target: u32,
        o: TypeId,
        fd: u32,
        g: SubgraphId,
        from: SubgraphId,
        depth: u32,
    ) {
        let s = self.s;
        if depth > s.fields.len() as u32 {
            return; // a loop; providers() reports it
        }
        self.select_sel(target, o, &s.requires[&(fd, g)], from, depth)
    }

    pub(super) fn select_sel(
        &mut self,
        target: u32,
        o: TypeId,
        sel: &'s KeySel,
        from: SubgraphId,
        depth: u32,
    ) {
        let s = self.s;
        for (i, (n, sub)) in sel.fields.iter().enumerate() {
            // every depth here is on `o`, where the parent's @provides applies too (a hop key)
            if sel.fargs[i].is_empty()
                && self
                    .provided(self.req.prov, o, *n)
                    .is_some_and(|k| covers(k, sub))
            {
                self.ensure(target, *n, sub);
                continue; // the parent's @provides gives it here
            }
            match self.provider(o, *n, sub, from) {
                // the rest below it: `below_parent`
                Ok(None) => self.req_field(
                    NONE,
                    from,
                    target,
                    NONE,
                    o,
                    *n,
                    &sel.fargs[i],
                    sub,
                    &mut Vec::new(),
                ),
                Ok(Some((h, k))) => {
                    let (kt, nfd) = self.prov_ty(o, *n);
                    let ksel = &s.ty(kt).keys[k as usize].sel;
                    if self.key_selectable(kt, ksel, from) {
                        for (kn, ks) in &ksel.fields {
                            self.ensure(target, *kn, ks);
                        }
                    } else if depth <= s.fields.len() as u32 {
                        // a hop key: what's here, and keys of whoever has the rest
                        self.select_sel(target, o, ksel, from, depth + 1);
                    }
                    if self.plan.has_req(nfd, h) {
                        self.select_required(target, o, nfd, h, from, depth + 1);
                    }
                }
                Err(()) => {}
            }
        }
        // `... on T { }` parts: on the object itself (or an interface it implements) they're its
        // own fields, under an abstract type they go under `... on T`
        for (tn, sub) in &sel.on {
            let Some(&t) = s.type_of_name.get(tn) else {
                continue;
            };
            if t == o || s.is_object(o) && s.possible_all(t).contains(&o) {
                self.select_sel(target, o, sub, from, depth);
            } else if !s.is_object(o) && s.possible_all(o).contains(&t) {
                self.ensure(target, s.typename, &KeySel::default());
                let node = self.get_or_append_child(target, SelectionKind::On(t));
                self.select_sel(node, t, sub, from, depth);
            }
        }
    }

    /// Is field `name` selected under `node` as written, unaliased, with no
    /// arguments or directives?
    fn selected_plain(&self, node: u32, name: u32) -> bool {
        let op = self.op;
        let mut c = self.plan.nodes[node as usize].first_child;
        while c != NONE {
            match self.plan.nodes[c as usize].kind {
                SelectionKind::Added(n) if n == name => return true,
                SelectionKind::Field(fid) => {
                    let f = &op.fields[fid as usize];
                    if f.name == name
                        && f.alias.is_none()
                        && f.args.0 == f.args.1
                        && f.dirs.0 == f.dirs.1
                    {
                        return true;
                    }
                }
                _ => {}
            }
            c = self.plan.nodes[c as usize].next_sibling;
        }
        false
    }
}

impl<'s, 'o> Plan<'s, 'o> {
    pub fn has_req(&self, fd: u32, sg: SubgraphId) -> bool {
        self.s.fields[fd as usize].flags & F_REQUIRES != 0
            && self.s.requires.contains_key(&(fd, sg))
    }
}

/// The @requires fetch being planned (`requires_fetch`)
pub(super) struct ReqSite {
    /// parent's node at its position: required leaves already selected there need no provider
    at: u32,
    /// and what the parent's @provides gives there: provided required
    /// fields are selected in the parent instead (`select_sel`)
    prov: u32,
    /// `@include`/`@skip` over the field it's for: what's fetched only for
    /// it (its providers) goes under them too, so nothing's fetched when it's off
    pub(super) conds: u32,
    /// the directives of that field itself
    pub(super) dirs: Span,
}

impl Default for ReqSite {
    fn default() -> Self {
        ReqSite {
            at: NONE,
            prov: NONE,
            conds: NONE,
            dirs: (0, 0),
        }
    }
}

impl ReqSite {
    /// The parent's position is for the providers only, not what goes below the parent
    fn clear_parent(&mut self) {
        self.at = NONE;
        self.prov = NONE;
    }
}
