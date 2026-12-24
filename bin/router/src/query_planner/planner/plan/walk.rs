//! Walking the operation: fields, inline fragments and spreads, deciding what each subgraph resolves where it is.

use super::defer::Place;
use super::*;

impl<'s, 'o> Planner<'s, 'o> {
    pub(super) fn walk_set(&mut self, c: SelectionContext, set: u32) {
        let mark = self.pending_keys.len();
        let held = self.held.len();
        let outer_set = std::mem::replace(&mut self.cur_set, set);
        for &sel in self.op.set(set) {
            match sel {
                Sel::Field(fid) => self.walk_field(c, fid),
                Sel::Inline(iid) => self.walk_inline(c, iid),
                Sel::Spread(sid) => self.walk_spread(c, sid),
            }
        }
        if self.held.len() > held {
            self.replay_held(held);
        }
        self.cur_set = outer_set;
        self.finish_pending(mark);
        let n = &self.plan.nodes[c.node as usize];
        if n.first_child == NONE && !matches!(n.kind, SelectionKind::Root) {
            self.append_node(c.node, SelectionKind::Added(self.s.typename));
        }
    }

    /// No children, or only spreads of fragments that came out empty (all
    /// their fields went to other subgraphs), which print as nothing. Also
    /// through inline fragments and conditions around them: empty ones print
    /// as nothing too.
    pub(super) fn prints_nothing(&self, node: u32) -> bool {
        let mut c = self.plan.nodes[node as usize].first_child;
        while c != NONE {
            let n = &self.plan.nodes[c as usize];
            let empty = match n.kind {
                SelectionKind::Spread(v, _) => {
                    self.prints_nothing(self.plan.variants[v as usize].root)
                }
                SelectionKind::Inline(_)
                | SelectionKind::On(_)
                | SelectionKind::Cond(_)
                | SelectionKind::Not(_)
                | SelectionKind::NoneOf(_) => self.prints_nothing(c),
                _ => false,
            };
            if !empty {
                return false;
            }
            c = n.next_sibling;
        }
        true
    }

    /// Can object type `o` show up at a `cur` position in `sg`? Asked for every escape replayed,
    /// a call of its own shows in the planning time
    #[inline(always)]
    fn can_be(&mut self, cur: TypeId, sg: SubgraphId, o: TypeId) -> bool {
        if self.s.is_object(cur) {
            return cur == o;
        }
        let (a, b) = self.possible_in(cur, sg);
        self.possible_pool[a as usize..b as usize].contains(&o)
    }

    /// How a fragment with type condition `cond` applies at a `cur` position in `sg`.
    pub(super) fn applies(&mut self, c: SelectionContext, cond: TypeId, set: u32) -> Apply {
        let (s, cur, outer, sg) = (self.s, c.ty, c.outer, c.sg);
        if cond == cur {
            return Apply::Plain(cond);
        }
        if s.is_object(cond) {
            if s.is_object(cur) {
                return if cur == cond {
                    Apply::Plain(cond)
                } else {
                    Apply::Skip
                };
            }
            let ok = s.ty(cur).possible.binary_search(&(cond, sg)).is_ok()
                && (outer == cur || self.can_be(outer, sg, cond))
                && self.in_scope(c, cond);
            return if ok { Apply::Plain(cond) } else { Apply::Skip };
        }
        let in_sg = s.in_sg(cond, sg);
        if s.is_object(cur) {
            if !has_type(&s.ty(cond).possible, cur) {
                return Apply::Skip;
            }
            // The subgraph must also know `cur` implements `cond`, or we can't
            // write the condition there and just select the fields directly.
            // Same when its `cond` doesn't have what's selected on `cur`.
            let known = in_sg
                && s.ty(cond).possible.binary_search(&(cur, sg)).is_ok()
                && (c.defer == NONE && !s.is_partial(cond, sg) || self.fits(c, cond, set));
            return if known {
                Apply::Plain(cur)
            } else {
                Apply::Direct(cur)
            };
        }
        let (a, b) = self.possible_in(cur, sg);
        let mut objs = Vec::new();
        let mut known = in_sg;
        for i in a..b {
            let o = self.possible_pool[i as usize];
            if !has_type(&s.ty(cond).possible, o) || (outer != cur && !self.can_be(outer, sg, o)) {
                continue;
            }
            if !self.in_scope(c, o) {
                known = false;
                continue;
            }
            known &= s.ty(cond).possible.binary_search(&(o, sg)).is_ok();
            objs.push(o);
        }
        if objs.is_empty() {
            return Apply::Skip;
        }
        if known {
            return Apply::Plain(cond);
        }
        Apply::Split(objs)
    }

    /// Can `set`, planned for the object type `c` is at, go under `... on held`: does the
    /// subgraph's `held` have the fields, and the keys for what's fetched apart?
    #[cold]
    #[inline(never)]
    fn fits(&mut self, c: SelectionContext, held: TypeId, set: u32) -> bool {
        let (s, op) = (self.s, self.op);
        if c.defer == NONE {
            let at = Place {
                prov: c.prov,
                defer: false,
            };
            return self.selectable_on(held, c.ty, c.sg, at, set, &mut SmallSet::new());
        }
        if !s.is_partial(held, c.sg) {
            return true;
        }
        // a field right in `set` that's fetched apart isn't written there, any other is
        op.set(set).iter().all(|&sel| {
            let Sel::Field(fid) = sel else {
                return true;
            };
            let name = op.fields[fid as usize].name;
            let here = |&fd: &u32| s.owns(fd, c.sg) || self.provided(c.prov, c.ty, name).is_some();
            let Some(fd) = s.field(c.ty, name).filter(here) else {
                return true;
            };
            s.field(held, name).is_some_and(|x| s.owns(x, c.sg)) || self.forced(c, fid, fd)
        })
    }

    pub(super) fn walk_inline(&mut self, c: SelectionContext, iid: u32) {
        let inl = &self.op.inlines[iid as usize];
        let frag = FragRef::Inline(iid).pack();
        let deferred =
            inl.dirs.0 != inl.dirs.1 && self.defer_walk.off != frag && self.deferrable(c, inl.dirs);
        let c = if deferred {
            let c = self.defer_if(c, frag, inl.dirs, |p, c| p.walk_inline(c, iid));
            SelectionContext { defer: frag, ..c }
        } else {
            c
        };
        let conds = if inl.dirs.0 == inl.dirs.1 || deferred && self.bare_defer(inl.dirs) {
            c.conds
        } else {
            self.push_cond(Guard::dirs(inl.dirs), c.conds)
        };
        let Some(cs) = inl.cond else {
            if deferred {
                let c = self.deferred_guards(c, inl.dirs, conds);
                return self.walk_set(c, inl.set);
            }
            let node = self.inline_node(c.node, iid);
            return self.walk_set(SelectionContext { node, conds, ..c }, inl.set);
        };
        let Some(t) = self.s.type_by_name(self.op.text(cs)) else {
            return self.record_issue(IssueKind::UnknownType, c.ty, NONE);
        };
        if t != c.ty && self.s.is_iobj(c.ty, c.sg) {
            return self.fetch_real(c, Item::inline(iid));
        }
        match self.applies(c, t, inl.set) {
            Apply::Skip => {}
            Apply::Plain(ty) => {
                let node = self.inline_node(c.node, iid);
                let root_obj = self.root_of(c, ty);
                let on = self.branch_on(c, t);
                self.walk_set(
                    SelectionContext {
                        under: self.under(t, ty),
                        node,
                        ty,
                        conds,
                        root_obj,
                        on,
                        ..c
                    },
                    inl.set,
                );
            }
            Apply::Direct(ty) => {
                let node = self.wrap(c.node, inl.dirs);
                let root_obj = self.root_of(c, ty);
                self.walk_set(
                    SelectionContext {
                        node,
                        ty,
                        outer: ty,
                        conds,
                        root_obj,
                        ..c
                    },
                    inl.set,
                );
            }
            Apply::Split(objs) => {
                self.plan.stats.splits += 1;
                let on = self.branch_on(c, t);
                for o in objs {
                    let at = self.get_or_append_child(c.node, SelectionKind::On(o));
                    let node = self.wrap(at, inl.dirs);
                    let root_obj = self.root_of(c, o);
                    self.walk_set(
                        SelectionContext {
                            node,
                            ty: o,
                            outer: o,
                            under: NONE,
                            conds,
                            root_obj,
                            on,
                            ..c
                        },
                        inl.set,
                    );
                }
            }
        }
    }

    /// The type condition paths below a written `... on t` carry: `t` when
    /// it picks a branch at an abstract position, else what's already there.
    /// Planner-made splits per object don't count: they share one content.
    pub(super) fn branch_on(&self, c: SelectionContext, t: TypeId) -> TypeId {
        if t != c.ty && !self.s.is_object(c.ty) {
            t
        } else {
            c.on
        }
    }

    pub(super) fn root_of(&self, c: SelectionContext, t: TypeId) -> TypeId {
        if c.path == 0 && self.s.is_object(t) {
            t
        } else {
            c.root_obj
        }
    }

    /// Can object type `o` show up where every filter allows?
    fn passes(&mut self, from: usize, sg: SubgraphId, o: TypeId) -> bool {
        for i in from..self.replays.filters.len() {
            let (t, outer) = self.replays.filters[i];
            if !self.can_be(t, sg, o) || !self.can_be(outer, sg, o) {
                return false;
            }
        }
        true
    }

    /// `replay` with one fresh filter.
    pub(super) fn replay_one(
        &mut self,
        c: SelectionContext,
        range: (u32, u32),
        base: u32,
        conds: u32,
        filter: (TypeId, TypeId),
        on: TypeId,
    ) {
        let mark = self.replays.filters.len();
        self.replays.filters.push(filter);
        self.replay(c, range, base, conds, mark, on);
        self.replays.filters.truncate(mark);
    }

    fn inline_node(&mut self, parent: u32, iid: u32) -> u32 {
        if let Some(n) = self.at_node.inline(parent, iid) {
            return n;
        }
        let n = self.append_node(parent, SelectionKind::Inline(iid));
        self.at_node.set_inline(parent, iid, n);
        n
    }

    /// `... @include(..) { }` wrapper when there are directives to keep.
    fn wrap(&mut self, node: u32, dirs: Span) -> u32 {
        if dirs.0 == dirs.1 {
            return node;
        }
        self.append_node(node, SelectionKind::Cond(dirs))
    }

    // At a keyed position the escape needs the original node to reuse its keys.
    // Wait until we know which fields stay here before adding a wrapper.
    fn deferred_guards(&mut self, c: SelectionContext, dirs: Span, conds: u32) -> SelectionContext {
        if conds == c.conds {
            return c;
        }
        if self.key_here(c, c.ty, c.sg).is_none() {
            let node = self.wrap(c.node, dirs);
            return SelectionContext { node, conds, ..c };
        }
        let local_guards = self.push_cond(Guard::dirs(dirs), c.local_guards);
        SelectionContext {
            local_guards,
            conds,
            ..c
        }
    }

    fn guarded_local(&mut self, mut c: SelectionContext, fid: u32) -> Option<SelectionContext> {
        if c.local_guards == NONE {
            return Some(c);
        }
        if self.has_here(c.node, c.ty, fid) {
            return None;
        }
        for guard in self.cond_list(c.local_guards) {
            c.node = self.find_cond(c.node, guard);
        }
        c.local_guards = NONE;
        Some(c)
    }

    pub(super) fn walk_spread(&mut self, c: SelectionContext, sid: u32) {
        let (s, op) = (self.s, self.op);
        let sp = &op.spreads[sid as usize];
        let fr = &op.frags[sp.frag as usize];
        let Some(t) = s.type_by_name(op.text(fr.cond)) else {
            self.record_issue(IssueKind::UnknownType, c.ty, NONE);
            return;
        };
        if t != c.ty && s.is_iobj(c.ty, c.sg) {
            return self.fetch_real(c, Item::spread(sid));
        }
        let frag = FragRef::Spread(sid).pack();
        let deferred =
            sp.dirs.0 != sp.dirs.1 && self.defer_walk.off != frag && self.deferrable(c, sp.dirs);
        let c = if deferred {
            let c = self.defer_if(c, frag, sp.dirs, |p, c| p.walk_spread(c, sid));
            SelectionContext { defer: frag, ..c }
        } else {
            c
        };
        let conds = if sp.dirs.0 == sp.dirs.1 {
            c.conds
        } else {
            self.push_cond(Guard::dirs(sp.dirs), c.conds)
        };
        if c.defer != NONE {
            // The spread guards apply to both local and deferred fields.
            let dc = if sp.dirs.0 == sp.dirs.1 || deferred && self.bare_defer(sp.dirs) {
                c
            } else {
                self.deferred_guards(c, sp.dirs, conds)
            };
            if self.defer_spread(dc, sid, t) {
                return;
            }
        }
        match self.applies(c, t, fr.set) {
            Apply::Skip => {}
            Apply::Plain(_) => {
                // a spread right at its own type keeps what the site was narrowed to
                let outer = if self.branches(sp.frag) {
                    self.narrowest(c, t)
                } else if t == c.ty {
                    c.outer
                } else {
                    t
                };
                self.spread_variant(c, sid, t, outer, conds)
            }
            // The subgraph can't take the fragment's condition here, so we use
            // a copy of the fragment on the object type(s) instead.
            Apply::Direct(o) => self.spread_variant(c, sid, o, o, conds),
            Apply::Split(objs) => {
                for o in objs {
                    self.spread_variant(c, sid, o, o, conds);
                }
            }
        }
    }

    /// Does the fragment pick between object types at its top level (an
    /// inline fragment or spread with another condition, here or nested, or
    /// a field some object returns a narrower type for)? Only then can a
    /// spread site's type cut something out of it.
    // Top-level per-object splits retain keys even for objects excluded at this site.
    fn branches(&mut self, frag: u32) -> bool {
        if let Some(&b) = self.branch_memo.get(&frag) {
            return b;
        }
        let op = self.op;
        let own = op.text(op.frags[frag as usize].cond);
        let b = self.set_branches(op.frags[frag as usize].set, own);
        self.branch_memo.insert(frag, b);
        b
    }

    fn set_branches(&mut self, set: u32, own: &str) -> bool {
        let (op, s) = (self.op, self.s);
        op.set(set).iter().any(|&sel| match sel {
            Sel::Field(fid) => {
                let f = &op.fields[fid as usize];
                let Some(t) = s.type_by_name(own) else {
                    return false;
                };
                let Some(fd) = s.field(t, f.name) else {
                    return false;
                };
                f.set != NONE && !s.is_object(t) && {
                    let r = s.fields[fd as usize].ret;
                    s.possible_all(t).iter().any(|&o| {
                        s.field(o, f.name)
                            .is_some_and(|g| s.fields[g as usize].ret != r)
                    })
                }
            }
            Sel::Inline(i) => {
                let inl = &op.inlines[i as usize];
                inl.cond.is_some_and(|c| op.text(c) != own) || self.set_branches(inl.set, own)
            }
            Sel::Spread(sid) => {
                let f = op.spreads[sid as usize].frag;
                op.text(op.frags[f as usize].cond) != own || self.branches(f)
            }
        })
    }

    /// Which of the site's types (its own, the field's) rules out the most of
    /// `t`'s objects in this subgraph; `t` itself when neither rules any out.
    fn narrowest(&mut self, c: SelectionContext, t: TypeId) -> TypeId {
        if self.s.is_object(t) {
            return t;
        }
        let key = (t, c.sg, c.ty, c.outer);
        if let Some(&n) = self.narrow_memo.get(&key) {
            return n;
        }
        let (a, b) = self.possible_in(t, c.sg);
        let (mut best, mut best_n) = (t, b - a);
        for site in [c.ty, c.outer] {
            let mut n = 0;
            for i in a..b {
                let o = self.possible_pool[i as usize];
                n += self.can_be(site, c.sg, o) as u32;
            }
            if n < best_n {
                (best, best_n) = (site, n);
            }
        }
        self.narrow_memo.insert(key, best);
        best
    }

    fn spread_variant(
        &mut self,
        c: SelectionContext,
        sid: u32,
        ty: TypeId,
        outer: TypeId,
        conds: u32,
    ) {
        let s = self.s;
        let frag = self.op.spreads[sid as usize].frag;
        let v = self.variant(frag, c.sg, ty, outer, c.prov, c.scope);
        // the spread's type condition (or the one the site is already under)
        // goes onto the paths of what the fragment plans below its root
        let written = s
            .type_by_name(self.op.text(self.op.frags[frag as usize].cond))
            .unwrap();
        let on = self.branch_on(c, written);
        // Same fragment spread twice into one selection: once is enough, its
        // escapes were replayed for this exact path already.
        if !self.same_spread.insert((c.node, v, conds)) {
            return;
        }
        let range = self.plan.variants[v as usize].esc;
        if !self.plan.variants[v as usize].empty || range.0 != range.1 {
            self.append_node(c.node, SelectionKind::Spread(v, sid));
        }
        if range.0 == range.1 {
            return;
        }
        if c.fetch == NONE {
            // inside another fragment: keep a reference, don't copy the list
            self.plan.stats.recorded += 1;
            self.recording.push(Escape {
                rel: c.path,
                conds,
                outer: c.outer,
                root_obj: c.root_obj,
                on,
                ..Escape::list(c.ty, c.sg, range, NONE)
            });
            return;
        }
        self.replay_one(c, range, c.path, conds, (c.ty, c.outer), on);
    }

    /// Plans the escapes of a fragment / unit at `base`. Escapes right at the
    /// root are dropped when their type can't show up there (`filters[from..]`).
    /// `on`: type condition for the first segment of paths in the list.
    fn replay(
        &mut self,
        c: SelectionContext,
        (a, b): (u32, u32),
        base: u32,
        conds: u32,
        from: usize,
        on: TypeId,
    ) {
        // fields with @requires, and keys whose fields come from other
        // subgraphs, go last: their providers can then ride along with
        // fetches the plain fields made (`provider_here`)
        // and `... @defer` ones after the primary's: a deferred field the primary has too finds
        // it there, wherever it's written (`defer_in_primary`)
        let rank =
            |e: &Escape| (e.defer != NONE) as u8 * 2 + ((e.req || e.hop) && !e.is_list()) as u8;
        let mut later = 0u8;
        // the clock once per list and again every 1024 escapes in it: this is the hottest loop,
        // a look in `replay_at` shows in the planning time
        let mut at = a;
        while at < b {
            let end = b.min(at + 1024);
            if self.steps_out_of_time((end - at) as usize) {
                return;
            }
            for i in at..end {
                let r = rank(&self.escapes[i as usize]);
                if r != 0 {
                    later |= 1 << r;
                    continue;
                }
                self.replay_at(c, i, base, conds, from, on);
            }
            at = end;
        }
        if later == 0 {
            return;
        }
        for r in 1..4 {
            if later & 1 << r == 0 {
                continue;
            }
            for i in a..b {
                if rank(&self.escapes[i as usize]) != r {
                    continue;
                }
                if self.step_out_of_time() {
                    return;
                }
                if r < 2 || !self.hold {
                    self.replay_at(c, i, base, conds, from, on);
                    continue;
                }
                let filters = self.replays.filters[from..].to_vec();
                self.held.push(Held {
                    c,
                    i,
                    base,
                    conds,
                    filters,
                    on,
                    block: self.defer_walk.cur,
                });
            }
        }
    }

    /// Replays the `... @defer` escapes put off since `mark` (see `local`)
    #[cold]
    #[inline(never)]
    pub(super) fn replay_held(&mut self, mark: usize) {
        let pending = self.pending_keys.len();
        for h in self.held.split_off(mark) {
            if self.step_out_of_time() {
                break;
            }
            let from = self.replays.filters.len();
            self.replays.filters.extend(h.filters);
            let cur = std::mem::replace(&mut self.defer_walk.cur, h.block);
            self.replay_at(h.c, h.i, h.base, h.conds, from, h.on);
            self.defer_walk.cur = cur;
            self.replays.filters.truncate(from);
        }
        self.finish_pending(pending);
    }

    fn replay_key(&mut self, e: &Escape, path: u32, c: &SelectionContext, conds: u32) -> ReplayKey {
        ReplayKey {
            list: e.range.0,
            path,
            fetch: c.fetch,
            conds,
            ty: e.ty,
            outer: e.outer,
            defer: if c.defer == NONE {
                NONE
            } else {
                self.defer_class(c.defer)
            },
        }
    }

    /// Notes `e`'s list replayed here: false when it was already.
    pub(super) fn first_replay(
        &mut self,
        e: &Escape,
        path: u32,
        c: &SelectionContext,
        conds: u32,
    ) -> bool {
        let key = self.replay_key(e, path, c, conds);
        let done = ReplayDone {
            typed: NONE,
            start: NONE,
            end: NONE,
            multi: (NONE, NONE),
            span: NONE,
            gen: self.replays.gen,
        };
        self.replays.done.insert(key, done).is_none()
    }

    /// Was `e`'s list planned at `fp` (its path, type conditions mostly left out) already?
    /// If that was under another type condition than `typed`, the fetches it reached only
    /// take the first branch's entities. They switch to their plain paths so this branch's go
    /// in too, instead of planning the whole list again for it. A fetch keyed by its typed
    /// path can't take them, so then the list is planned again after all.
    fn replayed(
        &mut self,
        e: &Escape,
        fp: u32,
        typed: u32,
        c: &SelectionContext,
        conds: u32,
    ) -> bool {
        let key = self.replay_key(e, fp, c, conds);
        let Some(d) = self.replays.done.get(&key).copied() else {
            let start = self.replays.narrowed.len() as u32;
            let done = ReplayDone {
                typed,
                start,
                end: NONE,
                multi: (self.multi_at(), NONE),
                span: NONE,
                gen: self.replays.gen,
            };
            self.replays.done.insert(key, done);
            return false;
        };
        // still being planned
        if d.start != NONE && d.end == NONE {
            return true;
        }
        // the same branch
        if d.typed == typed {
            let some = d.start != d.end || d.multi.0 != d.multi.1 || d.start == NONE;
            if some && d.span != ReplayDone::WIDE && self.plan.paths.plain[typed as usize] != typed
            {
                let mut span = d.span;
                if span == NONE {
                    span = self.replays.list_span(&d);
                    if let Some(d) = self.replays.done.get_mut(&key) {
                        d.span = span;
                    }
                }
                self.replays.note_span(span);
            }
            return true;
        }
        // noted without its fetches (see `again`), or before fetches were dropped and
        // renumbered: plan it again to be safe
        if d.start == NONE || d.gen != self.replays.gen {
            return false;
        }
        // owners it left to pick already picked: this branch's would come too late
        if d.multi.0 < self.replays.multi_off {
            return false;
        }
        let (start, end) = (
            d.start as usize,
            if d.span == ReplayDone::WIDE {
                d.start
            } else {
                d.end
            } as usize,
        );
        // for objects the first branch has: what's below its units is right already
        let known = self.in_branch(d.typed, typed);
        let exact = !self.clash.typed_exact.is_empty();
        for i in start..end {
            let f = self.replays.narrowed[i];
            if f == NONE {
                continue;
            }
            if f & Replays::SPAN != 0 {
                if known {
                    continue;
                }
                if exact || !self.replays.widens(f & !Replays::SPAN) {
                    return false;
                }
                continue;
            }
            let p = self.plan.fetches[(f & !Replays::NOTED) as usize].path;
            if self.plan.paths.plain[p as usize] != p && self.fetch_path(p) == p {
                return false;
            }
        }
        if known {
            for i in start..end {
                let f = self.replays.narrowed[i];
                if f & (Replays::SPAN | Replays::NOTED) == 0 {
                    self.widen_fetch(f);
                }
            }
            self.queue_again(d.multi, d.typed, typed);
            return true;
        }
        self.widen_all(start..end, d.multi, d.typed, typed);
        self.queue_again(d.multi, d.typed, typed);
        if let Some(d) = self.replays.done.get_mut(&key) {
            d.span = ReplayDone::WIDE;
        }
        true
    }

    /// The fetches in this range of `Replays::narrowed`, made for branch `from`, take every
    /// branch's entities from now on, `to`'s too. `queued`: the part of `multi_q` that's queued
    /// for `to` with it
    fn widen_all(&mut self, range: std::ops::Range<usize>, queued: (u32, u32), from: u32, to: u32) {
        for i in range {
            let f = self.replays.narrowed[i];
            if f == NONE {
                continue;
            }
            if f & Replays::SPAN != 0 {
                let span = f & !Replays::SPAN;
                let path = self.replays.spans[span as usize].path;
                let to = match to {
                    NONE => NONE,
                    to => self.plan.paths.rebase(path, from, to),
                };
                self.widen_span(span, queued, to);
                continue;
            }
            self.widen_fetch(f & !Replays::NOTED);
        }
    }

    /// Fetch `f` takes every branch's entities from now on. It stays one fetch: the other branch's
    /// units aren't noted, so a split per branch (`split_branches`) would leave them out
    #[inline(always)]
    fn widen_fetch(&mut self, f: u32) {
        let p = self.plan.fetches[f as usize].path;
        let plain = self.fetch_path(p);
        if plain != p || !bit(&self.branches.unsplit, f) {
            self.plan.fetches[f as usize].path = plain;
            set_bit(&mut self.branches.unsplit, f);
        }
    }

    fn widen_span(&mut self, span: u32, queued: (u32, u32), to: u32) {
        let s = &mut self.replays.spans[span as usize];
        if std::mem::replace(&mut s.wide, true) {
            return;
        }
        let (range, multi, path) = (s.start as usize..s.end as usize, s.multi, s.path);
        self.widen_all(range, multi, path, to);
        if to != NONE && (multi.0 < queued.0 || multi.1 > queued.1) {
            self.queue_again(multi, path, to);
        }
    }

    /// The fields that were left for `pick_owners` at `from` are queued for branch `to` too: the
    /// fetches they make come after this, and must take this branch's entities as well
    fn queue_again(&mut self, multi: (u32, u32), from: u32, to: u32) {
        for i in multi.0..multi.1 {
            let (c, e) = self.multi_q[(i - self.replays.multi_off) as usize];
            let rel = self.plan.paths.rebase(e.rel, from, to);
            if rel == NONE {
                continue;
            }
            let at = self.plan.paths.rebase(c.path, from, to);
            let c = SelectionContext {
                path: if at == NONE { c.path } else { at },
                ..c
            };
            self.multi_q.push((c, Escape { rel, ..e }));
        }
    }

    /// The unit at `c`'s node, planned for one branch only, is reached again. `noted`: the span of
    /// the fetches below it. When its objects aren't all `covered` by the first branch, the fetches
    /// take this one's too, or are placed again when that's not enough
    pub(super) fn unit_again(
        &mut self,
        c: SelectionContext,
        unit: u32,
        range: (u32, u32),
        e: &Escape,
        noted: u32,
        covered: bool,
    ) {
        let span = noted & !Replays::SPAN;
        if covered {
            return self.replays.note_span(span);
        }
        if let Some(at) = self.at_node.unit(c.node, unit) {
            *at = NONE;
        }
        if self.clash.typed_exact.is_empty() && self.replays.widens(span) {
            self.widen_span(span, (NONE, 0), e.rel);
        } else {
            self.replay_one(c, range, e.rel, e.conds, (e.ty, e.ty), NONE);
        }
    }

    /// Replays what's below a unit at `node`, planned there for the first time, and remembers the
    /// fetches it reaches when they're for one branch only (see `unit_again`)
    pub(super) fn replay_unit(
        &mut self,
        c: SelectionContext,
        unit: u32,
        range: (u32, u32),
        e: &Escape,
    ) {
        if range.0 == range.1 || self.plan.paths.plain[e.rel as usize] == e.rel {
            return self.replay_one(c, range, e.rel, e.conds, (e.ty, e.ty), NONE);
        }
        let (start, multi) = (self.replays.narrowed.len() as u32, self.multi_at());
        let (again, links) = (self.replays.plan_again, self.replays.ctx_links);
        let (left, off) = (self.replays.left, self.replays.multi_off);
        self.replay_one(c, range, e.rel, e.conds, (e.ty, e.ty), NONE);
        let end = self.replays.narrowed.len() as u32;
        let multi = (multi, self.multi_at());
        let again = self.replays.plan_again != again || self.replays.ctx_links != links;
        if start == end && multi.0 == multi.1 && !again {
            return;
        }
        let gen = self.replays.gen;
        let span = self.replays.span(Reached {
            path: e.rel,
            start,
            end,
            multi,
            left: self.replays.left != left || multi.0 != multi.1,
            off,
            wide: false,
            again,
            gen,
        });
        if let Some(at) = self.at_node.unit(c.node, unit) {
            *at = Replays::SPAN | span;
        }
    }

    /// Closes the range of fetches `replayed` noted for this list, when it opened it.
    /// `ctx`: it linked @fromContext values, which hang off this branch's own path, so
    /// another branch has to plan it again to link its own (or see `Replays::plan_again`).
    fn replayed_end(
        &mut self,
        e: &Escape,
        fp: u32,
        c: &SelectionContext,
        conds: u32,
        start: u32,
        ctx: bool,
    ) {
        let key = self.replay_key(e, fp, c, conds);
        let end = self.replays.narrowed.len() as u32;
        let multi = self.multi_at();
        let Some(d) = self.replays.done.get_mut(&key).filter(|d| d.start == start) else {
            return;
        };
        d.end = end;
        d.multi.1 = multi;
        if ctx {
            d.start = NONE;
        }
    }

    /// Where the next `multi_q` entry goes, counting the ones `pick_owners` took already
    fn multi_at(&self) -> u32 {
        self.replays.multi_off + self.multi_q.len() as u32
    }

    #[inline(always)]
    fn replay_at(
        &mut self,
        c: SelectionContext,
        i: u32,
        base: u32,
        conds: u32,
        from: usize,
        on: TypeId,
    ) {
        {
            let e = self.escapes[i as usize];
            let at_root = e.rel == 0;
            let path = self.plan.paths.concat_on(base, e.rel, on);
            let econds = self.chain_onto(e.conds, conds);
            // drop escapes for types that can't show up here: at the root by
            // their own type, deeper by the branch's root object type
            let probe = if at_root { e.at } else { e.root_obj };
            if probe != NONE && !self.passes(from, c.sg, probe) {
                return;
            }
            if !e.is_list() {
                if e.keyless() {
                    return; // fetched through its parent, see `lift`
                }
                if e.parked != NONE && !e.multi {
                    let p = self.parked_keys[e.parked as usize];
                    self.add_keys(p);
                }
                let defer = if e.defer != NONE { e.defer } else { c.defer };
                self.escape_at(
                    c,
                    Escape {
                        rel: path,
                        conds: econds,
                        defer,
                        ..e
                    },
                );
                return;
            }
            // below a `... @defer` fragment: its escapes are deferred too
            let c = if e.defer != NONE {
                SelectionContext {
                    defer: e.defer,
                    ..c
                }
            } else {
                c
            };
            // The same nested list at the same place was planned already. Only
            // for lists below the root, where the filter is fully in the key.
            let fp = if at_root { NONE } else { self.fpath(path) };
            if !at_root && self.replayed(&e, fp, path, &c, econds) {
                if !self.plan.stats.second_pass {
                    self.replays.skipped.push((c, e, path, econds));
                }
                return;
            }
            if at_root {
                let mark = self.replays.filters.len();
                self.replays.filters.push((e.ty, e.outer));
                self.replay(
                    c,
                    e.range,
                    path,
                    econds,
                    from,
                    if e.on != NONE { e.on } else { on },
                );
                self.replays.filters.truncate(mark);
            } else {
                let start = self.replays.narrowed.len() as u32;
                let links = self.replays.ctx_links;
                let again = self.replays.plan_again;
                self.replay_one(c, e.range, path, econds, (e.ty, e.outer), e.on);
                let ctx = self.replays.ctx_links != links || self.replays.plan_again != again;
                self.replayed_end(&e, fp, &c, econds, start, ctx);
            }
        }
    }

    /// Plans a fragment body once per (subgraph, type it's planned on). The
    /// type is the fragment's own condition, unless the subgraph can't use it
    /// at a spread; then it's an object type and the copy prints as `F_Type`.
    fn variant(
        &mut self,
        frag: u32,
        sg: SubgraphId,
        ty: TypeId,
        outer: TypeId,
        prov: u32,
        scope: u32,
    ) -> u32 {
        let on = NONE;
        let key = VariantKey {
            frag,
            sg,
            ty,
            outer,
            prov,
            scope,
        };
        if let Some(&v) = self.planned.variants.get(&key) {
            self.plan.stats.frag_reused += 1;
            return v;
        }
        self.plan.stats.frag_computed += 1;
        if self.s.type_name(ty) != self.op.text(self.op.frags[frag as usize].cond) {
            self.plan.stats.object_variants += 1;
        }
        let root = self.append_node(NONE, SelectionKind::Root);
        let mark = self.recording.len();
        let c = SelectionContext {
            outer,
            prov,
            on,
            scope,
            ..SelectionContext::new(sg, NONE, root, ty, 0)
        };
        self.walk_set(c, self.op.frags[frag as usize].set);
        let start = self.escapes.len() as u32;
        self.escapes.extend(self.recording.drain(mark..));
        let empty = self.plan.nodes[root as usize].first_child == NONE;
        self.plan.variants.push(FragmentVariant {
            frag,
            sg,
            ty,
            outer,
            root,
            esc: (start, self.escapes.len() as u32),
            empty,
        });
        let v = self.plan.variants.len() as u32 - 1;
        self.planned.variants.insert(key, v);
        v
    }

    pub(super) fn walk_field(&mut self, c: SelectionContext, fid: u32) {
        self.plan.stats.visited += 1;
        // out of time: the field is left out, like a masked one, and the plan is thrown away
        if self.op.masked(fid) || self.out_of_time() {
            return;
        }
        let s = self.s;
        let name = self.op.fields[fid as usize].name;
        if name == s.typename {
            // an interface object doesn't know the real type: ask a subgraph that does
            if s.is_iobj(c.ty, c.sg) {
                return self.fetch_real(c, Item::field(fid));
            }
            let Some(c) = self.guarded_local(c, fid) else {
                return;
            };
            let sig = self.op.fields[fid as usize].field_signature;
            if self.at_node.field(c.node, sig).is_none() {
                let n = self.append_node(c.node, SelectionKind::Field(fid));
                self.at_node.set_field(c.node, sig, n);
            }
            return;
        }
        let Some(fd) = s.field(c.ty, name) else {
            self.record_issue(IssueKind::UnknownField, c.ty, name);
            return;
        };
        if s.is_object(c.ty) {
            // a deferred copy of a leaf that's there already, planned once with a sibling's:
            // this block waits for that fetch (nothing to wait for in its own part or one
            // it's in)
            if c.defer != NONE
                && self.op.fields[fid as usize].set == NONE
                && (c.fetch as usize) < self.plan.fetches.len()
                && self.in_shared(c.node, c.ty, fid)
            {
                let (cur, part) = (
                    self.defer_walk.cur,
                    self.plan.fetches[c.fetch as usize].defer,
                );
                if cur != NONE
                    && !self.part_or_enclosing(part)
                    && !self.plan.defer_reads.contains(&(cur, c.fetch))
                {
                    self.plan.defer_reads.push((cur, c.fetch));
                }
                return;
            }
            // @requires needs an entity fetch (even back into this subgraph)
            if (c.defer == NONE || !self.forced(c, fid, fd)) && self.resolves(c, c.ty, fd) {
                let alias = self.needs_alias(c, fid, fd);
                self.local(c, fid, fd, alias);
            } else if c.prov != NONE && self.s.has_req(fd, c.sg) && self.req_provided(c, fd) {
                self.local_provided(c, fid, fd);
            } else {
                self.escape(c, fid, c.ty, fd);
            }
            return;
        }
        // an entity interface in a `... @defer` fragment: fetched again as the interface
        if c.defer != NONE && self.forced(c, fid, fd) {
            return self.escape(c, fid, c.ty, fd);
        }
        // Abstract position: stay abstract unless the object types disagree.
        let (a, b) = self.possible_in(c.ty, c.sg);
        let mut objs = std::mem::take(&mut self.tmp);
        objs.clear();
        for i in a..b {
            let o = self.possible_pool[i as usize];
            if c.outer == c.ty || self.can_be(c.outer, c.sg, o) {
                objs.push(o);
            }
        }
        let all_local = self.resolves(c, c.ty, fd)
            && objs
                .iter()
                .all(|&o| s.field(o, name).is_some_and(|f| self.resolves(c, o, f)));
        // an interface object on either side: fetch the field as the interface
        // (its objects have no keys there, or no objects here at all)
        if !all_local
            && !self.resolves(c, c.ty, fd)
            && (s.is_iobj(c.ty, c.sg) || s.owners(fd).iter().any(|&g| s.is_iobj(c.ty, g)))
        {
            self.tmp = objs;
            return self.escape(c, fid, c.ty, fd);
        }
        if all_local {
            // the objects that can be here may all return a narrower type than
            // the interface field does: plan the sub-selection on that one
            let narrow = objs.first().and_then(|&o| s.field(o, name)).filter(|&f| {
                let r = s.fields[f as usize].ret;
                r != s.fields[fd as usize].ret
                    && objs.iter().all(|&o| {
                        s.field(o, name)
                            .is_some_and(|g| s.fields[g as usize].ret == r)
                    })
            });
            self.tmp = objs;
            self.local(c, fid, narrow.unwrap_or(fd), false);
            return;
        }
        self.plan.stats.splits += 1;
        let objs_owned = objs.clone();
        self.tmp = objs;
        for o in objs_owned {
            let Some(fo) = s.field(o, name) else { continue };
            if self.resolves(c, o, fo) {
                let alias = self.typed_here(c.sg, fid, fo);
                let on = self.get_or_append_child(c.node, SelectionKind::On(o));
                let mark = self.pending_keys.len();
                self.local(
                    SelectionContext {
                        node: on,
                        ty: o,
                        outer: o,
                        under: NONE,
                        ..c
                    },
                    fid,
                    fo,
                    alias,
                );
                self.finish_pending(mark);
            } else if c.prov != NONE
                && self.s.has_req(fo, c.sg)
                && self.req_provided(SelectionContext { ty: o, ..c }, fo)
            {
                // what it requires is provided right here
                let on = self.get_or_append_child(c.node, SelectionKind::On(o));
                let mark = self.pending_keys.len();
                self.local_provided(
                    SelectionContext {
                        node: on,
                        ty: o,
                        outer: o,
                        under: NONE,
                        ..c
                    },
                    fid,
                    fo,
                );
                self.finish_pending(mark);
            } else {
                self.escape(c, fid, o, fo);
            }
        }
    }

    /// A field this subgraph resolves. Its sub-selection is a shared piece:
    /// planned once per (written content, subgraph, type), referenced here, and
    /// its escapes replayed for this path.
    /// `alias`: the subgraph types it unlike a sibling type does (`typed_here`)
    pub(super) fn local(&mut self, c: SelectionContext, fid: u32, fd: u32, alias: bool) {
        let Some(c) = self.guarded_local(c, fid) else {
            return;
        };
        let Some(node) = self.field_node(c, fid, alias) else {
            return;
        };
        let (path, ty) = self.child_pos(c, fid, fd);
        let prov = self.child_prov(c, fd);
        let scope = self.child_scope(c, fd);
        let set = self.op.fields[fid as usize].set;
        let mut piece = self.set_piece(set, c.sg, ty, prov, scope);
        if self.defer_walk.wrote_in_piece && c.fetch != NONE {
            piece = self.without_loop(node, piece, |me| me.set_piece(set, c.sg, ty, prov, scope));
        }
        let (root, range) = piece;
        // planned on the subgraph's narrower type, but the response's is abstract: it needs
        // the object types
        let sup = self.s.fields[fd as usize].ret;
        if ty != sup && !self.s.is_object(sup) {
            self.ensure(root, self.s.typename, &KeySel::default());
        }
        if !self.at_node.add_piece(node, root) {
            return; // same piece at the same node: escapes already planned
        }
        // fetches below go under the field's own @include/@skip too when the same path can be
        // there without them (another `t { u }`): they mustn't run then. Otherwise nothing's
        // there to fetch for anyway
        let c = if !self.cond_twins.is_empty() && self.cond_twins[fid as usize] {
            self.under_dirs(c, self.op.fields[fid as usize].dirs)
        } else {
            c
        };
        if !self.stashed.is_empty() {
            if let Some(sp) = self.stashed.remove(&root) {
                self.plan.spots.extend(sp);
            }
        }
        self.append_node(node, SelectionKind::Shared(root, ty));
        if range.0 == range.1 {
            return;
        }
        let range = self.split_off(c, fid, fd, range);
        if self.keyless > 0 {
            self.lift(c, fid, fd, range);
        }
        if c.fetch == NONE {
            self.plan.stats.recorded += 1;
            self.recording.push(Escape {
                rel: path,
                conds: c.conds,
                root_obj: c.root_obj,
                defer: c.defer,
                ..Escape::list(ty, c.sg, range, fid)
            });
            return;
        }
        // in a `... @defer` fragment at a position nobody can key: what's below
        // escapes from here is still deferred
        let pc = SelectionContext {
            node,
            ty,
            path,
            outer: ty,
            prov,
            on: NONE,
            under: NONE,
            ..c
        };
        // the same field written again later in this selection: its list may be what the
        // `... @defer` escapes here share, so they wait till that one's attached too
        let hold = self.defer && self.any_deferred(range) && self.key_shared(fid);
        let prev = std::mem::replace(&mut self.hold, hold);
        self.replay_one(pc, range, path, c.conds, (ty, ty), NONE);
        self.hold = prev;
    }

    /// Is anything in the list, or a list nested in it, from a `... @defer`?
    fn any_deferred(&self, (a, b): (u32, u32)) -> bool {
        (a..b).any(|i| {
            let e = &self.escapes[i as usize];
            e.defer != NONE || e.is_list() && self.any_deferred(e.range)
        })
    }

    /// Does object field `fd` go under an alias here: can a same-named field typed otherwise
    /// end up next to it in the subgraph's selection set?
    #[inline]
    pub(super) fn needs_alias(&mut self, c: SelectionContext, fid: u32, fd: u32) -> bool {
        self.s.apart(fd) && self.alias_for_type(c, fid, fd)
    }

    /// `needs_alias`, for a field that's typed unlike another somewhere
    #[inline(never)]
    fn alias_for_type(&mut self, c: SelectionContext, fid: u32, fd: u32) -> bool {
        let s = self.s;
        // the per-object copies of a split sit side by side
        if s.field_apart(fd) && self.split_copy(c) {
            return true;
        }
        // other objects only show up next to it when narrowed from an abstract type, or as a
        // unit's own field in `_entities`, next to other types' units
        let narrowed = c.outer != c.ty;
        if !narrowed && (self.unit_top != fid || c.path != 0 || c.fetch != NONE) {
            // a named fragment is planned once, not knowing what it's spread next to
            return self.typed_beside(c.sg, fid, fd);
        }
        let sg_typed = s.sg_typed.contains_key(&(fd, c.sg));
        if narrowed && sg_typed {
            return true;
        }
        // in a unit it only meets a same-named field when written more than once
        (s.field_apart(fd) || sg_typed) && self.key_shared(fid) || self.typed_beside(c.sg, fid, fd)
    }

    /// Does `sg` type field `fd` its own way, so that `fid` can't be under its response key next
    /// to another written field that's selected from `sg` too?
    #[inline]
    fn typed_beside(&mut self, sg: SubgraphId, fid: u32, fd: u32) -> bool {
        self.s.sg_typed_any(fd)
            && (self.s.sg_typed_apart(fd) || self.op.fields[fid as usize].alias.is_some())
            && self.s.sg_typed.contains_key(&(fd, sg))
            && self.apart_beside(sg, fid, fd)
    }

    /// `typed_beside`, looked up in the operation
    #[cold]
    #[inline(never)]
    fn apart_beside(&mut self, sg: SubgraphId, fid: u32, fd: u32) -> bool {
        let (s, op, root) = (self.s, self.op, self.plan.root_ty());
        let links = self.set_links.get_or_insert_with(|| SetLinks::new(op));
        let types = self.set_types.get_or_insert_with(|| set_types(s, op, root));
        let shape = s.leaf_shape_in(fd, sg);
        let apart = |f: u32| s.owns(f, sg) && s.leaf_shape_in(f, sg) != shape;
        let found = links.same_place(op, fid);
        found.iter().any(|&x| {
            let ty = types[links.field_in[x as usize] as usize];
            let name = op.fields[x as usize].name;
            if ty == NONE {
                return false;
            }
            match s.field(ty, name) {
                // an interface's own field, or each object's when the subgraph doesn't have that
                Some(f) if s.is_object(ty) || s.owns(f, sg) => apart(f),
                _ => s
                    .possible_all(ty)
                    .iter()
                    .any(|&o| s.field(o, name).is_some_and(apart)),
            }
        })
    }

    /// Is this one of the per-object copies of an abstract type condition the subgraph
    /// doesn't know (`Apply::Split`)?
    fn split_copy(&self, c: SelectionContext) -> bool {
        c.on != NONE && c.on != c.ty && !self.s.is_object(c.on)
    }

    /// A field the subgraph types differently (say nullable) selected under a
    /// type condition: next to the same response key on a sibling type the
    /// subgraph may reject the operation unless one of them is aliased.
    /// So it's aliased (`typed_alias`), and the response renamed back. Same for a field
    /// typed unlike its sibling type's one in the supergraph already (`JSON` vs `String`),
    /// when another written field has its response key.
    fn typed_here(&mut self, sg: SubgraphId, fid: u32, fd: u32) -> bool {
        self.s.sg_typed.contains_key(&(fd, sg)) || self.s.field_apart(fd) && self.key_shared(fid)
    }

    /// Does another written field of `fid`'s selection set (through fragments) have its
    /// response key?
    #[cold]
    fn key_shared(&mut self, fid: u32) -> bool {
        let op = self.op;
        let links = self.set_links.get_or_insert_with(|| SetLinks::new(op));
        let key = op.fields[fid as usize].key;
        let (mut frags, mut sets) = (Vec::new(), Vec::new());
        links.up(links.field_in[fid as usize], &mut frags, &mut sets);
        sets.iter()
            .any(|&set| key_count(op, set, key, &mut frags) > 1)
    }

    /// Can this subgraph resolve `fd` on `o` here: it owns it (and there's no
    /// @requires to satisfy), or a parent field's @provides says so.
    fn resolves(&self, c: SelectionContext, o: TypeId, fd: u32) -> bool {
        (self.s.owns(fd, c.sg) && !self.s.has_req(fd, c.sg))
            || self
                .provided(c.prov, o, self.s.fields[fd as usize].name)
                .is_some()
    }

    /// Does a parent field's @provides give every field `fd` requires here?
    /// Then it's resolved right here, its required fields selected next to it.
    #[cold]
    #[inline(never)]
    fn req_provided(&self, c: SelectionContext, fd: u32) -> bool {
        let r = &self.s.requires[&(fd, c.sg)];
        r.on.is_empty()
            && !r.args
            && !r.fields.is_empty()
            && r.fields.iter().all(|(n, sub)| {
                self.provided(c.prov, c.ty, *n)
                    .is_some_and(|k| covers(k, sub) || self.prov_covers(k, sub, c.ty, *n, c.sg))
            })
    }

    /// `covers`, and below a provided field what `sg` resolves itself on
    /// the type it returns counts too.
    fn prov_covers(&self, have: &KeySel, want: &KeySel, o: TypeId, n: u32, sg: SubgraphId) -> bool {
        let s = self.s;
        let Some(f) = s.field(o, n) else { return false };
        let t = s.fields[f as usize].ret;
        want.on.is_empty()
            && want
                .fields
                .iter()
                .all(|(m, w)| match have.fields.iter().find(|(x, _)| x == m) {
                    Some((_, h)) => self.prov_covers(h, w, t, *m, sg),
                    None => {
                        s.field(t, *m)
                            .is_some_and(|mf| s.owns(mf, sg) && !self.s.has_req(mf, sg))
                            && (w.fields.is_empty() && w.on.is_empty()
                                || self.key_selectable(
                                    s.fields[s.field(t, *m).unwrap() as usize].ret,
                                    w,
                                    sg,
                                ))
                    }
                })
    }

    #[cold]
    #[inline(never)]
    fn local_provided(&mut self, c: SelectionContext, fid: u32, fd: u32) {
        let Some(c) = self.guarded_local(c, fid) else {
            return;
        };
        self.ensure_sub(c.node, &self.s.requires[&(fd, c.sg)]);
        self.local(c, fid, fd, false);
    }

    /// The provided sub-selection for field `name` on `o`, if it's provided.
    pub(super) fn provided(&self, prov: u32, o: TypeId, name: u32) -> Option<&'s KeySel> {
        if prov == NONE {
            return None;
        }
        let k = self.provs[prov as usize];
        let tname = self.s.ty(o).name;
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

    /// Under field `fd` resolved here: which other subgraphs could fetch the same object (they
    /// own `fd` and get to its parent too: a key, the query type, or the same way down), and
    /// for a union they all return the members they all have. `@shareable` is the same data
    /// whoever answers, so a member one of them can't return isn't there.
    #[inline]
    pub(super) fn child_scope(&mut self, c: SelectionContext, fd: u32) -> u32 {
        if self.s.partial_unions.is_empty() {
            return NONE;
        }
        self.scope_of(c, fd)
    }

    #[cold]
    #[inline(never)]
    fn scope_of(&mut self, c: SelectionContext, fd: u32) -> u32 {
        let s = self.s;
        let from_parent =
            |h: SubgraphId| c.scope != NONE && self.scopes[c.scope as usize].0.contains(&h);
        let keyed = !s.ty(c.ty).keys.is_empty();
        let others: Vec<SubgraphId> = s
            .owners(fd)
            .iter()
            .copied()
            .filter(|&h| {
                h != c.sg
                    && (c.ty == s.query
                        || from_parent(h)
                        || keyed && self.key_for(c.ty, h, c.sg).is_some())
            })
            .collect();
        if others.is_empty() {
            return NONE;
        }
        let ret = s.fields[fd as usize].ret;
        let members = if s.partial_unions.binary_search(&ret).is_ok() {
            let (a, b) = self.possible_in(ret, c.sg);
            let possible = &s.ty(ret).possible;
            Some(
                self.possible_pool[a as usize..b as usize]
                    .iter()
                    .copied()
                    .filter(|&o| {
                        others
                            .iter()
                            .all(|&h| possible.binary_search(&(o, h)).is_ok())
                    })
                    .collect(),
            )
        } else {
            None
        };
        let scope = (others, members);
        if let Some(i) = self.scopes.iter().position(|x| *x == scope) {
            return i as u32;
        }
        self.scopes.push(scope);
        self.scopes.len() as u32 - 1
    }

    /// The object types a union position can be after `child_scope`: false for one the other
    /// subgraphs that could answer don't have.
    fn in_scope(&self, c: SelectionContext, o: TypeId) -> bool {
        if c.scope == NONE || c.path != 0 {
            return true;
        }
        match &self.scopes[c.scope as usize].1 {
            Some(members) => members.contains(&o),
            None => true,
        }
    }

    /// What's provided under field `fd` resolved here: its own @provides,
    /// else what the parent's @provides lists below it.
    pub(super) fn child_prov(&mut self, c: SelectionContext, fd: u32) -> u32 {
        let s = self.s;
        let own = s.provides.get(&(fd, c.sg));
        let k = own
            .or_else(|| self.provided(c.prov, c.ty, s.fields[fd as usize].name))
            .filter(|k| !k.fields.is_empty() || !k.on.is_empty());
        let Some(k) = k else { return NONE };
        let addr = k as *const KeySel as usize;
        if let Some(&id) = self.prov_ids.get(&addr) {
            return id;
        }
        self.provs.push(k);
        let id = self.provs.len() as u32 - 1;
        self.prov_ids.insert(addr, id);
        id
    }

    pub(super) fn set_piece(
        &mut self,
        set: u32,
        sg: SubgraphId,
        ty: TypeId,
        prov: u32,
        scope: u32,
    ) -> (u32, (u32, u32)) {
        let on = NONE;
        let ctx = self.ctx_reads.at(set);
        // the same written content can be a context position in one place and not another
        let key = PieceKey {
            content: self.op.set_sig[set as usize],
            ctx,
            sg,
            ty,
            prov,
            scope,
        };
        if let Some(&p) = self.planned.pieces.get(&key) {
            self.plan.stats.pieces_reused += 1;
            return p;
        }
        self.plan.stats.pieces += 1;
        let root = self.append_node(NONE, SelectionKind::Root);
        let mark = self.recording.len();
        let c = SelectionContext {
            prov,
            on,
            scope,
            ..SelectionContext::new(sg, NONE, root, ty, 0)
        };
        self.walk_set(c, set);
        if ctx != ContextSet::NONE {
            self.ctx_select(root, ty, sg, ctx);
            self.context_pieces.insert(root, ctx);
        }
        // whoever reads the response needs the object type at an abstract position
        let first = self.plan.nodes[root as usize].first_child;
        if first == NONE || !self.s.is_object(ty) {
            self.ensure(root, self.s.typename, &KeySel::default());
        } else if self.prints_nothing(root) {
            // fragments whose fields all went elsewhere, so far: checked again at the end
            self.spread_only.push(root);
        }
        let start = self.escapes.len() as u32;
        self.escapes.extend(self.recording.drain(mark..));
        let p = (root, (start, self.escapes.len() as u32));
        self.planned.pieces.insert(key, p);
        p
    }

    /// The (deduplicated) node for a written field; None when it has no sub-selection.
    /// `alias`: under its typed alias (`typed_here`)
    pub(super) fn field_node(&mut self, c: SelectionContext, fid: u32, alias: bool) -> Option<u32> {
        // The same written field can reach one selection several times (many
        // fragments on one object, or escapes replayed into one entity fetch).
        // Select it once and merge the sub-selections.
        let f = &self.op.fields[fid as usize];
        let node = match self.at_node.field(c.node, f.field_signature) {
            Some(n) => n,
            None => {
                let n = if alias {
                    let kind = self.renamed(fid, c.ty);
                    self.append_node(c.node, kind)
                } else {
                    self.take_added(c.node, fid)
                        .unwrap_or_else(|| self.append_node(c.node, SelectionKind::Field(fid)))
                };
                self.at_node.set_field(c.node, f.field_signature, n);
                n
            }
        };
        (f.set != NONE).then_some(node)
    }

    /// A copy of plain written `fid { }` we added already (a @requires selection planned
    /// before it) becomes the written field: one field, the two selections merged under it
    fn take_added(&mut self, node: u32, fid: u32) -> Option<u32> {
        let f = &self.op.fields[fid as usize];
        if f.set == NONE || f.alias.is_some() || f.args.0 != f.args.1 || f.dirs.0 != f.dirs.1 {
            return None;
        }
        let mut c = self.plan.nodes[node as usize].first_child;
        while c != NONE {
            if self.plan.nodes[c as usize].kind == SelectionKind::Added(f.name) {
                self.plan.nodes[c as usize].kind = SelectionKind::Field(fid);
                return Some(c);
            }
            c = self.plan.nodes[c as usize].next_sibling;
        }
        None
    }

    fn renamed(&mut self, fid: u32, ty: TypeId) -> SelectionKind {
        let key = self.op.keys.name(self.op.fields[fid as usize].key);
        let pair = (
            typed_alias(&self.op.keys, self.s, key, self.s.type_name(ty)),
            key.to_string(),
        );
        if !self.plan.renames.contains(&pair) {
            self.plan.renames.push(pair);
        }
        SelectionKind::Typed(fid, ty)
    }

    pub(super) fn child_pos(&mut self, c: SelectionContext, fid: u32, fd: u32) -> (u32, TypeId) {
        let fdef = &self.s.fields[fd as usize];
        let path = self.plan.paths.child(
            c.path,
            self.op.fields[fid as usize].key,
            fdef.list_depth(),
            c.on,
        );
        (path, self.ret_in(fd, c.sg))
    }

    /// The type field `fd` returns in `sg`. A subgraph can return its own (`[Book]` where the
    /// supergraph has `[Media]`): what's under the field is planned on that one there
    pub(super) fn ret_in(&self, fd: u32, sg: SubgraphId) -> TypeId {
        let narrowed = if self.s.sg_ret.is_empty() {
            None
        } else {
            self.s.sg_ret.get(&(fd, sg))
        };
        narrowed.copied().unwrap_or(self.s.fields[fd as usize].ret)
    }
}

/// A nested escape list replayed into a fetch, at a path, under conditions, deferred or not
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct ReplayKey {
    list: u32,
    path: u32,
    fetch: u32,
    conds: u32,
    ty: TypeId,
    outer: TypeId,
    /// the `... @defer` it's replayed in, as `Planner::defer_class` (NONE: none): the same
    /// list in a deferred copy and in a plain one goes to different fetches
    defer: u32,
}

/// A nested list's first replay: the branch (typed path) it was planned for, and the range
/// of `Replays::narrowed` it added
#[derive(Clone, Copy)]
pub(super) struct ReplayDone {
    pub(super) typed: u32,
    pub(super) start: u32,
    pub(super) end: u32,
    /// the range of `multi_q` it added (counted as `multi_at`)
    pub(super) multi: (u32, u32),
    /// its range as one of `Replays::spans`, NONE until it's reached again, `WIDE` once its
    /// fetches were widened to their plain paths
    pub(super) span: u32,
    /// `Replays::gen` when noted: fetch ids are only good within one
    pub(super) gen: u32,
}

impl ReplayDone {
    const WIDE: u32 = NONE - 1;
}

/// A selection set planned in a subgraph (`set_piece`): the same one again, in the same place,
/// comes back from `Planned::pieces` as (root node, escapes)
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct PieceKey {
    /// what's written in it
    content: u32,
    /// the context selections that go in
    ctx: ContextSet,
    sg: SubgraphId,
    ty: TypeId,
    prov: u32,
    scope: u32,
}

/// A fragment's copy for a subgraph and position (`variant`), and `Planned::variants`' key
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct VariantKey {
    frag: u32,
    sg: SubgraphId,
    ty: TypeId,
    outer: TypeId,
    prov: u32,
    scope: u32,
}
