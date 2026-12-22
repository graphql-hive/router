//! @fromContext: where a context value comes from and what has to be selected for it.

use super::*;
use crate::query_planner::planner::schema::CtxArg;

/// Fragment spreads `mark_ctx_in` walked: (set, position, its type, read as, contexts above)
type Walked = FxMap<(u32, u32, TypeId, TypeId, Box<[u32]>), ()>;

/// The context selections the operation's @fromContext arguments read, and which of them each
/// written selection set has to have
pub(super) struct ContextReads<'s> {
    /// (context, selection) of each argument the operation may use
    selections: Vec<(u32, &'s KeySel)>,
    /// by written selection set, empty without `selections`: what a reader below reads here, the
    /// nearest position that sets its context
    sets: Vec<ContextSet>,
    /// `words` words per `ContextSet`, a bit per entry of `selections`
    bits: Vec<u64>,
    words: usize,
}

/// Some of `ContextReads::selections`: a number per different set of them, 0 for none
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct ContextSet(u32);

impl ContextSet {
    pub(super) const NONE: Self = Self(0);
}

impl<'s> ContextReads<'s> {
    pub(super) fn new(s: &'s Schema<'s>, op: &Op) -> Self {
        let selections = if s.ctx_args.is_empty() {
            Vec::new()
        } else {
            argument_selections(s, op)
        };
        Self {
            words: selections.len().div_ceil(64),
            selections,
            sets: Vec::new(),
            bits: Vec::new(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.selections.is_empty()
    }

    /// What the written selection set `set` has to have
    pub(super) fn at(&self, set: u32) -> ContextSet {
        if self.sets.is_empty() {
            return ContextSet::NONE;
        }
        self.sets[set as usize]
    }

    /// Selection `i` when it's in `set`
    fn selection_in(&self, set: ContextSet, i: usize) -> Option<(u32, &'s KeySel)> {
        let at = set.0.checked_sub(1)?;
        let word = self.bits[at as usize * self.words + i / 64];
        (word & 1 << (i % 64) != 0).then(|| self.selections[i])
    }

    /// Fills `sets` in from `marks`, `words` words per written selection set
    fn number(&mut self, marks: &[u64]) {
        let mut seen: FxMap<&[u64], ContextSet> = FxMap::default();
        let sets = marks.chunks_exact(self.words).map(|m| {
            if m.iter().all(|&w| w == 0) {
                return ContextSet::NONE;
            }
            let next = ContextSet(seen.len() as u32 + 1);
            *seen.entry(m).or_insert_with(|| {
                self.bits.extend_from_slice(m);
                next
            })
        });
        self.sets = sets.collect();
    }
}

/// The context and selection of each @fromContext argument of a field the operation names
#[cold]
fn argument_selections<'s>(s: &'s Schema<'s>, op: &Op) -> Vec<(u32, &'s KeySel)> {
    let mut out: Vec<(u32, &'s KeySel)> = Vec::new();
    let mut keys: Vec<&(u32, SubgraphId)> = s.ctx_args.keys().collect();
    keys.sort_unstable();
    // the fields a @requires of a written field selects read contexts too
    let mut required: Vec<u32> = Vec::new();
    for (&(fd, _), sel) in &s.requires {
        if op
            .fields
            .iter()
            .any(|f| f.name == s.fields[fd as usize].name)
        {
            key_sel_names(sel, &mut required);
        }
    }
    for k in keys {
        let name = s.fields[k.0 as usize].name;
        if !op.fields.iter().any(|f| f.name == name) && !required.contains(&name) {
            continue;
        }
        for a in &s.ctx_args[k] {
            if !out
                .iter()
                .any(|(c, sel)| *c == a.ctx && std::ptr::eq(*sel, &a.sel))
            {
                out.push((a.ctx, &a.sel));
            }
        }
    }
    out
}

/// `mark_ctx_sets`' walk
struct ContextMarks {
    /// the contexts read, sorted
    contexts: Vec<u32>,
    walked: Walked,
    /// `ContextReads::words` words per written selection set
    marks: Vec<u64>,
}

impl<'s, 'o> Planner<'s, 'o> {
    /// Does field `fd` read @fromContext arguments in `sg`? A planner-added one is then fetched
    /// apart, through an entity fetch that gets the context value (`req_field`)
    #[inline]
    pub(super) fn reads_ctx(&self, fd: u32, sg: SubgraphId) -> bool {
        !self.s.ctx_args.is_empty() && self.s.ctx_args.contains_key(&(fd, sg))
    }

    /// Marks the selection sets @fromContext readers read from: for each reader, the nearest
    /// position above its object whose type sets the context (what `ctx_anc` picks).
    /// Farther ones that set it too get nothing selected.
    #[cold]
    #[inline(never)]
    pub(super) fn mark_ctx_sets(&mut self) {
        let mut contexts: Vec<u32> = self.ctx_reads.selections.iter().map(|x| x.0).collect();
        contexts.sort_unstable();
        contexts.dedup();
        let above = vec![NONE; contexts.len()];
        let mut m = ContextMarks {
            contexts,
            walked: FxMap::default(),
            marks: vec![0; self.op.sets.len() * self.ctx_reads.words],
        };
        let (root, ty) = (self.op.root, self.plan.root_ty());
        self.mark_ctx_in(&mut m, root, root, ty, ty, &above);
        self.ctx_reads.number(&m.marks);
    }

    /// Marks the selection `a` reads as read at `set`
    fn mark_ctx(&self, m: &mut ContextMarks, set: u32, a: &CtxArg) {
        let reads = &self.ctx_reads;
        let Some(i) = reads
            .selections
            .iter()
            .position(|&(c, sel)| c == a.ctx && std::ptr::eq(sel, &a.sel))
        else {
            return;
        };
        m.marks[set as usize * reads.words + i / 64] |= 1 << (i % 64);
    }

    /// `set` is (part of) position `pos` of type `pos_ty`, read as `ty`; `above` has, per
    /// context, the nearest position strictly above `pos` that sets it. A fragment spread
    /// again with all of that the same marks nothing new (marks only turn on), so `walked`
    /// has the ones done: fragments that spread the next one twice stay linear.
    fn mark_ctx_in(
        &self,
        m: &mut ContextMarks,
        set: u32,
        pos: u32,
        pos_ty: TypeId,
        ty: TypeId,
        above: &[u32],
    ) {
        let s = self.s;
        let op = self.op;
        // what children of `pos` see above them
        let here: Vec<u32> = m
            .contexts
            .iter()
            .zip(above)
            .map(|(&cx, &a)| {
                if self.ctx_objs(pos_ty, cx).is_empty() {
                    a
                } else {
                    pos
                }
            })
            .collect();
        for item in op.set(set) {
            match *item {
                Sel::Field(fid) => {
                    // taken out (authorization, say): it reads nothing
                    if op.masked(fid) {
                        continue;
                    }
                    let f = &op.fields[fid as usize];
                    let Some(fd) = s.field(ty, f.name) else {
                        continue;
                    };
                    for ((_, _), args) in s.ctx_args.iter().filter(|((d, _), _)| *d == fd) {
                        for a in args {
                            let Ok(k) = m.contexts.binary_search(&a.ctx) else {
                                continue;
                            };
                            if above[k] != NONE {
                                self.mark_ctx(m, above[k], a);
                            }
                        }
                    }
                    // what its @requires selects can read a context too
                    if s.fields[fd as usize].flags & F_REQUIRES != 0 {
                        for ((_, _), sel) in s.requires.iter().filter(|((d, _), _)| *d == fd) {
                            self.mark_req_ctx(m, ty, sel, above, &here);
                        }
                    }
                    if f.set != NONE {
                        let ret = s.fields[fd as usize].ret;
                        self.mark_ctx_in(m, f.set, f.set, ret, ret, &here);
                    }
                }
                Sel::Inline(iid) => {
                    let inl = &op.inlines[iid as usize];
                    let t = inl
                        .cond
                        .and_then(|c| s.type_by_name(op.text(c)))
                        .unwrap_or(ty);
                    self.mark_ctx_in(m, inl.set, pos, pos_ty, t, above);
                }
                Sel::Spread(sid) => {
                    let fr = &op.frags[op.spreads[sid as usize].frag as usize];
                    let t = s.type_by_name(op.text(fr.cond)).unwrap_or(ty);
                    let key = (fr.set, pos, pos_ty, t, Box::from(above));
                    if m.walked.insert(key, ()).is_none() {
                        self.mark_ctx_in(m, fr.set, pos, pos_ty, t, above);
                    }
                }
            }
        }
    }

    /// `mark_ctx_in` for a @requires selection `sel` on `ty`: a field in it that reads a context
    /// reads it from the nearest position that sets it, above `ty`'s for a field right on `ty`
    /// (`above`), from `ty`'s own position on for one deeper (`here`)
    #[cold]
    #[inline(never)]
    fn mark_req_ctx(
        &self,
        m: &mut ContextMarks,
        ty: TypeId,
        sel: &KeySel,
        at: &[u32],
        below: &[u32],
    ) {
        let s = self.s;
        for (n, sub) in &sel.fields {
            let Some(fd) = s.field(ty, *n) else { continue };
            for ((_, _), args) in s.ctx_args.iter().filter(|((d, _), _)| *d == fd) {
                for a in args {
                    let Ok(k) = m.contexts.binary_search(&a.ctx) else {
                        continue;
                    };
                    if at[k] != NONE {
                        self.mark_ctx(m, at[k], a);
                    }
                }
            }
            if !sub.fields.is_empty() || !sub.on.is_empty() {
                self.mark_req_ctx(m, s.fields[fd as usize].ret, sub, below, below);
            }
        }
        for (tn, sub) in &sel.on {
            if let Some(&t) = s.type_of_name.get(tn) {
                self.mark_req_ctx(m, t, sub, at, below);
            }
        }
    }

    /// A type that sets a context the operation reads: its selection goes
    /// right here (what this subgraph has, keys of whoever has the rest).
    /// `set`: which of them go in
    #[cold]
    #[inline(never)]
    pub(super) fn ctx_select(&mut self, root: u32, ty: TypeId, sg: SubgraphId, set: ContextSet) {
        let s = self.s;
        if s.is_object(ty) || s.ctx_of.contains_key(&ty) {
            return self.ctx_select_at(root, ty, sg, set);
        }
        // abstract: the objects here that set it, each under its own condition
        let (a, b) = self.possible_in(ty, sg);
        let objs: Vec<TypeId> = self.possible_pool[a as usize..b as usize]
            .iter()
            .copied()
            .filter(|o| s.ctx_of.contains_key(o))
            .collect();
        for o in objs {
            self.ensure(root, s.typename, &KeySel::default());
            let node = self.get_or_append_child(root, SelectionKind::On(o));
            self.ctx_select_at(node, o, sg, set);
        }
    }

    fn ctx_select_at(&mut self, root: u32, ty: TypeId, sg: SubgraphId, set: ContextSet) {
        let s = self.s;
        let Some(cs) = s.ctx_of.get(&ty) else { return };
        for i in 0..self.ctx_reads.selections.len() {
            let Some((cx, sel)) = self.ctx_reads.selection_in(set, i) else {
                continue;
            };
            if !cs.contains(&cx) {
                continue;
            }
            // __typename for representations, if a provider has some of it
            self.ensure(root, s.typename, &KeySel::default());
            self.sel_keys = true;
            self.select_sel(root, ty, sel, sg, 0);
            for (tn, sub) in &sel.on {
                let Some(&t) = s.type_of_name.get(tn) else {
                    continue;
                };
                if t != ty && !s.possible_all(ty).contains(&t) {
                    continue;
                }
                let node = if t == ty {
                    root
                } else {
                    self.get_or_append_child(root, SelectionKind::On(t))
                };
                self.select_sel(node, t, sub, sg, 0);
            }
            self.sel_keys = false;
        }
    }

    /// A field with only @fromContext arguments, in its own subgraph's entity
    /// fetch whose representations are at or below every ancestor it reads
    /// from: each representation has one value, so it's resolved right here.
    #[cold]
    #[inline(never)]
    pub(super) fn ctx_here(&mut self, c: SelectionContext, e: &Escape) -> u32 {
        let s = self.s;
        let x = &self.plan.fetches[c.fetch as usize];
        if e.sg != c.sg
            || !x.is_entity()
            || e.field.written().is_none()
            || (e.rel != c.path && !self.above(c.path, e.rel))
        {
            return NONE;
        }
        let Some(fd) = s.field(e.ty, self.op.fields[e.field.field_id() as usize].name) else {
            return NONE;
        };
        let Some(args) = s.ctx_args.get(&(fd, e.sg)) else {
            return NONE;
        };
        if !s.requires[&(fd, e.sg)].is_empty() {
            return NONE;
        }
        let fp = self.plan.paths.plain[x.path as usize];
        for a in args {
            let (anc, t) = self.ctx_anc(e.rel, a.ctx);
            if anc == NONE {
                return NONE;
            }
            let pa = self.plan.paths.plain[anc as usize];
            if pa != fp && !self.above(pa, fp) {
                return NONE;
            }
            // the ancestor is this fetch's base: what its parent can't give
            // would be fetched by this very fetch
            let psg = self.plan.fetches[x.parent as usize].sg;
            if pa == fp
                && self
                    .ctx_objs(t, a.ctx)
                    .into_iter()
                    .any(|o| self.ctx_from_self(o, &a.sel, psg, e.sg))
            {
                return NONE;
            }
        }
        let at = self.ctx_node(c, e.rel, e.conds);
        if at != NONE {
            self.ctx_link(c, e, fd, c.fetch);
        }
        at
    }

    /// Is some top-level field of `sel` on `t` (or its `on` parts) not
    /// resolved by `parent` but by `sg`?
    fn ctx_from_self(&self, t: TypeId, sel: &KeySel, parent: SubgraphId, sg: SubgraphId) -> bool {
        let s = self.s;
        let any = |t: TypeId, sel: &KeySel| {
            sel.fields.iter().any(|&(n, _)| {
                s.field(t, n)
                    .is_some_and(|f| !s.owns(f, parent) && s.owns(f, sg))
            })
        };
        any(t, sel)
            || sel
                .on
                .iter()
                .any(|(tn, sub)| s.type_of_name.get(tn).is_some_and(|&o| any(o, sub)))
    }

    /// The node at `rel` below the replay's base. `c.node` may hold a shared
    /// piece, so the fields on the way are selected again next to it (the
    /// subgraph merges them) and the piece stays as it is.
    fn ctx_node(&mut self, c: SelectionContext, rel: u32, conds: u32) -> u32 {
        if rel == c.path {
            return c.node;
        }
        let segs = self.plan.paths.segments(rel);
        let skip = self.plan.paths.segments(c.path).len();
        let (mut find, mut node) = (c.node, c.node);
        let mut seen = Vec::new();
        for &(k, _, on) in &segs[skip..] {
            if on != NONE {
                node = self.get_or_append_child(node, SelectionKind::On(on));
            }
            seen.clear();
            self.fields_of(find, &mut seen);
            let Some(&(_, n)) = seen
                .iter()
                .find(|x| x.0 == k && self.there_under(x.1, conds))
            else {
                return NONE;
            };
            node = self.get_or_append_child(node, self.plan.nodes[n as usize].kind);
            find = n;
        }
        node
    }

    /// Is field node `n` there whenever something under `conds` is? One with an
    /// `@include`/`@skip` of its own only when `conds` has it, or when no other copy of the
    /// field can be there without it
    fn there_under(&self, n: u32, conds: u32) -> bool {
        let (SelectionKind::Field(fid) | SelectionKind::Typed(fid, _)) =
            self.plan.nodes[n as usize].kind
        else {
            return true;
        };
        if self.cond_twins.is_empty() || !self.cond_twins[fid as usize] {
            return true;
        }
        let have = self.cond_list(conds);
        cond_dirs(self.op, self.op.fields[fid as usize].dirs)
            .into_iter()
            .all(|dir| {
                have.iter().any(|guard| match guard.kind() {
                    GuardKind::Dirs(d) => self.op.text(d) == self.op.text(dir),
                    GuardKind::NoneOf(_) => false,
                })
            })
    }

    /// Is `ty` the type at `rel` (the replay's base type when it's the base)?
    pub(super) fn path_ty_is(&self, rel: u32, c: SelectionContext, ty: TypeId) -> bool {
        if rel == c.path {
            return c.ty == ty;
        }
        self.plan.path_type(rel) == ty
    }

    /// The types that set context `cx` at a `t` position: `t` itself, or
    /// the objects of abstract `t` that do.
    fn ctx_objs(&self, t: TypeId, cx: u32) -> Vec<TypeId> {
        let s = self.s;
        let sets = |t: &TypeId| s.ctx_of.get(t).is_some_and(|v| v.contains(&cx));
        if sets(&t) {
            return vec![t];
        }
        if s.is_object(t) {
            return Vec::new();
        }
        s.possible_all(t).iter().copied().filter(sets).collect()
    }

    /// Nearest ancestor above `rel` whose type sets context `cx`, and its type.
    fn ctx_anc(&self, rel: u32, cx: u32) -> (u32, TypeId) {
        let mut p = rel;
        while p != 0 {
            p = self.plan.paths.nodes[p as usize].0;
            let t = self.plan.path_type(p);
            if t != NONE && !self.ctx_objs(t, cx).is_empty() {
                return (p, t);
            }
        }
        (NONE, NONE)
    }

    /// The ancestor each @fromContext argument of `fd` reads from: the
    /// nearest one above the entity whose type sets the context. Its value
    /// is selected there (`ctx_select`); what the ancestor's fetch can't
    /// resolve comes from providers first, and this fetch waits for them.
    #[cold]
    #[inline(never)]
    pub(super) fn ctx_link(&mut self, c: SelectionContext, e: &Escape, fd: u32, rf: u32) {
        self.ctx_link_at(c.fetch, e.rel, e.sg, e.ty, fd, rf);
    }

    /// `ctx_link` for field `fd` on `ty` at `rel` in `sg`, planned from fetch `from`
    pub(super) fn ctx_link_at(
        &mut self,
        from: u32,
        rel: u32,
        sg: SubgraphId,
        ty: TypeId,
        fd: u32,
        rf: u32,
    ) {
        let s = self.s;
        self.replays.ctx_links += 1;
        for (j, a) in s.ctx_args[&(fd, sg)].iter().enumerate() {
            let (anc, t) = self.ctx_anc(rel, a.ctx);
            if anc == NONE {
                self.record_issue(IssueKind::NoContextAncestor, ty, s.fields[fd as usize].name);
                continue;
            }
            if !self.plan.fetches[rf as usize]
                .ctx
                .iter()
                .any(|x| x.0 == fd && x.1 == j as u32)
            {
                self.plan.fetches[rf as usize].ctx.push((fd, j as u32, anc));
            }
            if anc == 0 {
                self.ctx_root(from, t, &a.sel, rf);
                continue;
            }
            // the fetch that selected the ancestor's field
            let pa = self.plan.paths.plain[anc as usize];
            let mut f = from;
            while f != NONE
                && !self.above(
                    self.plan.paths.plain[self.plan.fetches[f as usize].path as usize],
                    pa,
                )
            {
                f = self.plan.fetches[f as usize].parent;
            }
            if f == NONE {
                continue;
            }
            let mut deps = Vec::new();
            for o in self.ctx_objs(t, a.ctx) {
                self.ctx_deps(f, o, anc, &a.sel, &mut deps);
            }
            self.add_deps(rf, deps);
        }
    }

    /// The root type sets the context: its selection comes from root fetches
    /// (the one at the top of `f`'s chain when it can), before `rf`.
    #[cold]
    #[inline(never)]
    fn ctx_root(&mut self, mut f: u32, t: TypeId, sel: &'s KeySel, rf: u32) {
        let s = self.s;
        while self.plan.fetches[f as usize].parent != NONE {
            f = self.plan.fetches[f as usize].parent;
        }
        let mut deps = Vec::new();
        for (i, (n, sub)) in sel.fields.iter().enumerate() {
            let Some(fd) = s.field(t, *n) else { continue };
            let top = self.plan.fetches[f as usize].sg;
            let g = if s.owns(fd, top) || self.op.mutation {
                top
            } else {
                s.owners(fd).first().copied().unwrap_or(top)
            };
            let rf0 = match self.root_memo.get(&g) {
                _ if g == top => f,
                Some(&x) => x,
                None => {
                    let x = self.new_fetch(g, NONE, 0, false);
                    self.root_memo.insert(g, x);
                    x
                }
            };
            let root = self.plan.fetches[rf0 as usize].root;
            self.req_field(rf0, g, root, 0, t, *n, &sel.fargs[i], sub, &mut deps);
            deps.push(rf0);
        }
        self.add_deps(rf, deps);
    }

    /// Fetches the context selection `sel` at `anc` (type `t`, selected in
    /// fetch `f`) waits for: providers of what `f` can't resolve there, and
    /// hops below fields it can (like `below_parent`).
    fn ctx_deps(&mut self, f: u32, t: TypeId, anc: u32, sel: &'s KeySel, deps: &mut Vec<u32>) {
        let s = self.s;
        let x = &self.plan.fetches[f as usize];
        let sg = x.sg;
        let at = SelectionContext::new(sg, f, x.root, t, anc);
        deps.extend(self.providers_of(at, t, anc, sel, &mut Vec::new()));
        // the selection itself is already in `f` (`ctx_select`): this node only collects
        let scratch = self.append_node(NONE, SelectionKind::Root);
        for (i, (n, sub)) in sel.fields.iter().enumerate() {
            let Some(fd) = s.field(t, *n) else { continue };
            if !s.owns(fd, sg)
                || (sub.fields.is_empty() && sub.on.is_empty())
                || self.key_selectable(s.fields[fd as usize].ret, sub, sg)
            {
                continue;
            }
            if self.provider(t, *n, sub, sg) != Ok(None) {
                continue;
            }
            self.req_field(f, sg, scratch, anc, t, *n, &sel.fargs[i], sub, deps);
        }
        for (tn, sub) in &sel.on {
            let Some(&o) = s.type_of_name.get(tn) else {
                continue;
            };
            self.ctx_deps(f, o, anc, sub, deps);
        }
    }
}
