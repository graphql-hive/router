//! @defer: which fragments really get deferred and the fetches their fields go to.

use super::*;
use crate::query_planner::planner::op::same_tokens;
use crate::query_planner::planner::text;

/// What `selectable_on` has to know of the place a selection is written at
#[derive(Clone, Copy)]
pub(super) struct Place {
    /// the parent field's `@provides`
    pub(super) prov: u32,
    /// is it in a `... @defer` fragment
    pub(super) defer: bool,
}

impl<'s, 'o> Planner<'s, 'o> {
    /// Root field `fid` of a `... @defer` fragment in another part's root fetch: planned as
    /// `fid { ... @defer { … } }`, the field here and what's below it fetched apart where it
    /// can be keyed. `narrow`: what's below goes under a condition on the field's type. False
    /// for a leaf
    #[cold]
    #[inline(never)]
    pub(super) fn defer_below(&mut self, c: SelectionContext, fid: u32, narrow: bool) -> bool {
        let (s, op) = (self.s, self.op);
        let f = &op.fields[fid as usize];
        if f.set == NONE || f.name == s.typename || op.masked(fid) {
            return false;
        }
        let Some(fd) = s.field(c.ty, f.name) else {
            return false;
        };
        let Some(mut node) = self.field_node(c, fid, false) else {
            return true;
        };
        let (path, ty) = self.child_pos(c, fid, fd);
        if narrow {
            node = self.get_or_append_child(node, SelectionKind::On(ty));
        }
        let prov = self.child_prov(c, fd);
        let set = f.set;
        self.walk_set(
            SelectionContext {
                node,
                ty,
                path,
                outer: ty,
                prov,
                on: NONE,
                under: NONE,
                ..c
            },
            set,
        );
        // the field isn't planned as a piece here (`set_piece`), so what's below reads its
        // context values from this selection
        let ctx = self.ctx_reads.at(set);
        if ctx != ContextSet::NONE && !self.piece_reads(node, ctx) {
            self.ctx_select(node, ty, c.sg, ctx);
        }
        true
    }

    /// Is there a piece right below `node` with the context selections of `ctx` in it already?
    fn piece_reads(&self, node: u32, ctx: ContextSet) -> bool {
        self.plan
            .children(node)
            .any(|n| match self.plan.nodes[n as usize].kind {
                SelectionKind::Shared(r, _) => self.context_pieces.get(&r) == Some(&ctx),
                _ => false,
            })
    }

    /// `... @defer` (no `if: false`; other directives on it go along) with no other type
    /// condition at an object position the subgraph can key itself at:
    /// its fields are fetched again from here, in a deferred block. Anywhere
    /// else it's planned like any fragment (deferring is only a hint).
    #[cold]
    #[inline(never)]
    pub(super) fn deferrable(&self, c: SelectionContext, dirs: Span) -> bool {
        let s = self.s;
        self.is_defer(dirs) && c.ty != s.query && c.ty != s.mutation && c.ty != s.subscription
    }

    /// `... @defer(if: $v)`: walked once more, not deferred, into the first part on unless `$v`
    /// (`walk`), and the deferred copy goes on under on unless `!$v`: the same request runs
    /// whichever way `$v` goes, never both
    #[cold]
    #[inline(never)]
    pub(super) fn defer_if(
        &mut self,
        c: SelectionContext,
        id: u32,
        dirs: Span,
        walk: impl Fn(&mut Self, SelectionContext),
    ) -> SelectionContext {
        let Some((_, Some(v))) = text::defer_dir(self.op.text(dirs)) else {
            return c;
        };
        // with a nested `@defer` inside, its fetches would be shared with the deferred copy's and
        // wait on that copy's fetch: so only the deferred copy is planned, as for a root one
        let set = FragRef::unpack(id).set(self.op);
        if self.defers_inside(set) {
            return c;
        }
        let (off, on) = self.defer_off_on(v);
        let prev = std::mem::replace(&mut self.defer_walk.off, id);
        let node = self.get_or_append_child(c.node, SelectionKind::NoneOf(off));
        let conds = self.push_cond(Guard::none_of(off), c.conds);
        walk(self, SelectionContext { node, conds, ..c });
        self.defer_walk.off = prev;
        let conds = self.push_cond(Guard::none_of(on), c.conds);
        SelectionContext { conds, ..c }
    }

    /// The conditions of `@defer(if: $v)`: (the copy kept in place, when `$v` is off; the
    /// deferred copy, when it is on)
    pub(super) fn defer_off_on(&mut self, v: &'o str) -> (u32, u32) {
        self.plan.defer_ifs = true;
        let atom = |want| cond::Atom { var: v, want };
        (
            self.none_of(vec![atom(true)], true),
            self.none_of(vec![atom(false)], true),
        )
    }

    /// The first `... @defer` written like `d` (labels aside): one list replayed
    /// in fragments written alike shares its fetches, as the executor gives one planned block's
    /// request to each of them. In a plain copy, or in a fragment written otherwise, it doesn't
    #[cold]
    #[inline(never)]
    pub(super) fn defer_class(&mut self, d: u32) -> u32 {
        if let Some(&k) = self.defer_walk.classes.get(&d) {
            return k;
        }
        let op = self.op;
        let frag = FragRef::unpack(d);
        let alike = |other: FragRef| written_alike(op, other, frag);
        // the first one of the same kind, by index
        let first = match frag {
            FragRef::Inline(n) => (0..n).map(FragRef::Inline).find(|&i| alike(i)),
            FragRef::Spread(n) => (0..n).map(FragRef::Spread).find(|&i| alike(i)),
        };
        let k = first.map_or(d, FragRef::pack);
        self.defer_walk.classes.insert(d, k);
        k
    }

    /// `@defer` on it, without `if: false`
    pub(super) fn is_defer(&self, dirs: Span) -> bool {
        self.defer && text::defer_dir(self.op.text(dirs)).is_some()
    }

    /// Only `@defer` on it, without `if: false`
    pub(super) fn bare_defer(&self, dirs: Span) -> bool {
        self.defer && text::bare_defer(self.op.text(dirs))
    }

    /// The block of root-level `... @defer` `id`, in the block it's written in
    #[cold]
    #[inline(never)]
    pub(super) fn root_block(&mut self, id: u32) -> u32 {
        let next = self.plan.defers.len() as u32;
        let key = self.defer_walk.key(id, self.defer_walk.cur);
        let b = *self.defer_walk.ids.entry(key).or_insert(next);
        if b == next {
            self.plan.defers.push(Defer {
                inline: id,
                path: 0,
                parent: self.defer_walk.cur,
            });
        }
        b
    }

    /// The root fetch for root field `fid` in the current root-level block, and, when it's
    /// another part's (that one only when it has this very field already: anything new in it
    /// would hold the first part back), that field's node and how many of `wraps` lead to it
    #[cold]
    #[inline(never)]
    pub(super) fn defer_root(
        &mut self,
        fid: u32,
        fd: u32,
        wraps: &[Guard],
    ) -> (u32, Option<(u32, usize)>) {
        let b = self.defer_walk.cur;
        let set = self.op.fields[fid as usize].set;
        let t = self.s.fields[fd as usize].ret;
        // only when that subgraph can get the deferred selection, by itself or through keys it
        // can select, or the fetch has it whole already (hops and all)
        let can = |me: &Self, f: u32, n: u32| {
            let g = me.plan.fetches[f as usize].sg;
            set == NONE || me.same_subtree(n, fid) || me.reach(g, t, set)
        };
        let primary = self
            .root_memo
            .values()
            .find_map(|&f| self.field_under(f, wraps, fid, |n| can(self, f, n)));
        // else an enclosing block's root fetch that has it or can get it: this block comes after
        // that one
        let primary = primary.or_else(|| {
            let mut e = self.plan.defers[b as usize].parent;
            while e != NONE {
                let found = self.defer_walk.roots.iter().find_map(|(&(_, rb), &f)| {
                    (rb == e).then_some(())?;
                    self.field_under(f, wraps, fid, |n| can(self, f, n))
                });
                if found.is_some() {
                    return found;
                }
                e = self.plan.defers[e as usize].parent;
            }
            None
        });
        // else a sibling block's that has it whole (the first one): this block waits for that
        // fetch
        let primary = primary.or_else(|| {
            let found = self
                .defer_walk
                .roots
                .iter()
                .filter(|&(&(_, rb), _)| rb != b)
                .filter_map(|(_, &f)| {
                    self.field_under(f, wraps, fid, |n| self.same_subtree(n, fid))
                })
                .min()?;
            if !self.plan.defer_reads.contains(&(b, found.0)) {
                self.plan.defer_reads.push((b, found.0));
            }
            Some(found)
        });
        if let Some((f, n, depth)) = primary {
            // spelled another way: still that field, its selection goes in there. Noted where it
            // is, below the first `depth` conditions: a copy without them isn't that one
            let mut at = self.plan.fetches[f as usize].root;
            for &d in &wraps[..depth] {
                at = self.cond_child(at, d).unwrap_or(at);
            }
            let sig = self.op.fields[fid as usize].field_signature;
            self.at_node.add_field(at, sig, n);
            return (f, Some((n, depth)));
        }
        let owners = self.s.owners(fd);
        // the primary (or a block this one is in) has this response key from an owner that can
        // get the copy or part of it, under other conditions: the copy goes in that request too, so the subgraph reads the field
        // once. Two requests would be two reads, put together by position
        let key = self.op.fields[fid as usize].key;
        // the primary's requests, then those of the blocks this one is in: it comes after them
        let mut mine: Vec<u32> = owners
            .iter()
            .filter_map(|g| self.root_memo.get(g))
            .copied()
            .collect();
        let mut e = self.plan.defers[b as usize].parent;
        while e != NONE {
            mine.extend(
                owners
                    .iter()
                    .filter_map(|&g| self.defer_walk.roots.get(&(g, e))),
            );
            e = self.plan.defers[e as usize].parent;
        }
        if let Some(&f) = mine.iter().find(|&&f| {
            let g = self.plan.fetches[f as usize].sg;
            self.reads_key(self.plan.fetches[f as usize].root, key)
                && (set == NONE || self.reach(g, t, set) || self.owns_some(g, t, set))
        }) {
            return (f, None);
        }
        let pref = owners
            .iter()
            .copied()
            .find(|&g| self.defer_walk.roots.contains_key(&(g, b)))
            .unwrap_or(owners[0]);
        let g = self.root_owner(fid, fd, pref);
        if let Some(&f) = self.defer_walk.roots.get(&(g, b)) {
            return (f, None);
        }
        let f = self.new_fetch(g, NONE, 0, false);
        self.plan.fetches[f as usize].defer = b;
        self.defer_walk.roots.insert((g, b), f);
        (f, None)
    }

    /// Root field `fid` (same alias, name, arguments and directives) in fetch `f`, right at its
    /// root or below the conditions of `wraps` it has already (outermost first, the deepest
    /// one wins), passing `ok`: the fetch, that field's node and how many of `wraps` lead to
    /// it. Compared as written, not by source text: a space in the arguments is still the same
    /// field. Below the conditions this field is under anyway, so it's on whenever this one is
    fn field_under(
        &self,
        f: u32,
        wraps: &[Guard],
        fid: u32,
        ok: impl Fn(u32) -> bool,
    ) -> Option<(u32, u32, usize)> {
        let mut path = vec![self.plan.fetches[f as usize].root];
        for &d in wraps {
            let Some(m) = self.cond_child(path[path.len() - 1], d) else {
                break;
            };
            path.push(m);
        }
        path.iter().enumerate().rev().find_map(|(depth, &at)| {
            self.plan
                .children(at)
                .find(|&n| {
                    matches!(self.plan.nodes[n as usize].kind,
                    SelectionKind::Field(x) if self.same_written(x, fid))
                        && ok(n)
                })
                .map(|n| (f, n, depth))
        })
    }

    /// The primary root fetches have root field `fid` whole between them: each of its fields is
    /// in some copy of `fid` there (in a fetch, or in a piece split off to a subgraph), right at
    /// the root or below conditions of `wraps`. The deferred copy is written from the primary's
    /// data, there's nothing to plan. Pieces are shared, so nothing goes in there anyway. `ty`
    /// is the type `fid` returns
    pub(super) fn primary_has(&self, fid: u32, ty: TypeId, wraps: &[Guard]) -> bool {
        let copies = std::cell::RefCell::new(Vec::new());
        for &f in self.root_memo.values() {
            let mut at = self.plan.fetches[f as usize].root;
            let mut path = vec![at];
            for &d in wraps {
                let Some(m) = self.cond_child(at, d) else {
                    break;
                };
                at = m;
                path.push(m);
            }
            for at in path {
                let sg = Some(self.plan.fetches[f as usize].sg);
                for c in self.plan.children(at) {
                    self.in_piece(c, sg, &|n, sg| {
                        if matches!(self.plan.nodes[n as usize].kind,
                            SelectionKind::Field(x) if self.same_written(x, fid))
                        {
                            copies.borrow_mut().push((n, sg));
                        }
                        false
                    });
                }
            }
        }
        let copies = copies.into_inner();
        let set = self.op.fields[fid as usize].set;
        if set == NONE || copies.is_empty() {
            return !copies.is_empty();
        }
        // primary fetches merged right at this response key bring the rest (a root query of
        // another subgraph under a field returning the query type, say)
        let key = self.op.fields[fid as usize].key;
        let paths = &self.plan.paths;
        let below: Vec<(u32, Option<SubgraphId>)> = (self.plan.fetches.iter())
            .filter(|c| {
                let p = paths.plain[c.path as usize];
                c.defer == NONE
                    && c.parent != NONE
                    && self.root_memo.values().any(|&f| f == c.parent)
                    && paths.nodes[p as usize].0 == 0
                    && paths.nodes[p as usize].1 == key
            })
            .map(|c| (c.root, Some(c.sg)))
            .collect();
        self.op.set(set).iter().all(|&sel| {
            copies
                .iter()
                .chain(&below)
                .any(|&(n, sg)| self.sel_covered(n, ty, sg, sel))
        })
    }

    /// `sg` has a field of `set` on `t` itself (the rest comes from other subgraphs)
    fn owns_some(&self, sg: SubgraphId, t: TypeId, set: u32) -> bool {
        self.op.set(set).iter().any(|&sel| {
            let Sel::Field(x) = sel else {
                return false;
            };
            let name = self.op.fields[x as usize].name;
            name != self.s.typename
                && self
                    .s
                    .field(t, name)
                    .is_some_and(|fd| self.s.owners(fd).contains(&sg))
        })
    }

    /// Response key `key` right below node `n`, maybe below conditions or in a piece
    fn reads_key(&self, n: u32, key: u32) -> bool {
        self.plan
            .children(n)
            .any(|c| match self.plan.nodes[c as usize].kind {
                SelectionKind::Field(x) => self.op.fields[x as usize].key == key,
                SelectionKind::Cond(_)
                | SelectionKind::NoneOf(_)
                | SelectionKind::Shared(..)
                | SelectionKind::Unit(..) => {
                    let r = match self.plan.nodes[c as usize].kind {
                        SelectionKind::Shared(r, _) | SelectionKind::Unit(r, _) => r,
                        _ => c,
                    };
                    self.reads_key(r, key)
                }
                _ => false,
            })
    }

    /// Field node `n` of subgraph `sg` has all of `fid`'s selection, written the same (maybe
    /// more). `ty` is the type `fid` returns
    pub(super) fn field_covers(&self, n: u32, ty: TypeId, sg: SubgraphId, fid: u32) -> bool {
        let set = self.op.fields[fid as usize].set;
        set == NONE || self.node_covers(n, ty, Some(sg), set)
    }

    /// Every field of `set` is right below node `n`, written the same, all the way down. A
    /// fragment in `set` says no
    fn node_covers(&self, n: u32, ty: TypeId, sg: Option<SubgraphId>, set: u32) -> bool {
        self.op
            .set(set)
            .iter()
            .all(|&sel| self.sel_covered(n, ty, sg, sel))
    }

    /// Selection `sel` on type `ty` is right below node `n`, written the same, all the way down.
    /// `sg` is the subgraph `n` is read from, `None` when not known
    fn sel_covered(&self, n: u32, ty: TypeId, sg: Option<SubgraphId>, sel: Sel) -> bool {
        match sel {
            Sel::Inline(i) => return self.inline_covered(n, ty, sg, i),
            Sel::Spread(sp) => return self.spread_covered(n, sg, sp),
            Sel::Field(_) => {}
        }
        let Sel::Field(x) = sel else {
            return false;
        };
        let fx = &self.op.fields[x as usize];
        // any object's `__typename` comes along with it, but an interface object's subgraph
        // only knows the interface's name: the real one is fetched apart (`fetch_real`)
        if fx.name == self.s.typename {
            return match sg {
                Some(g) => !self.s.is_iobj(ty, g),
                None => !self.s.iobjs.contains(&ty),
            };
        }
        let Some(fd) = self.s.field(ty, fx.name) else {
            return false;
        };
        let ret = self.s.fields[fd as usize].ret;
        let found = |m: u32, sg| match self.plan.nodes[m as usize].kind {
            SelectionKind::Field(y) if self.same_written(x, y) => {
                fx.set == NONE || self.node_covers(m, ret, sg, fx.set)
            }
            _ => false,
        };
        self.plan.children(n).any(|m| self.in_piece(m, sg, &found))
    }

    /// Inline fragment `i` (no directives) on type `ty` is right below node `n`: one with the
    /// same type condition, no directives either, has all of its selection
    fn inline_covered(&self, n: u32, ty: TypeId, sg: Option<SubgraphId>, i: u32) -> bool {
        let op = self.op;
        let inl = &op.inlines[i as usize];
        if inl.dirs.0 != inl.dirs.1 {
            return false;
        }
        let cond = inl.cond.map(|c| op.text(c));
        let Some(on) = cond.map_or(Some(ty), |c| self.s.type_by_name(c)) else {
            return false;
        };
        let found = |m: u32, sg| match self.plan.nodes[m as usize].kind {
            SelectionKind::Inline(j) => {
                let other = &op.inlines[j as usize];
                other.dirs.0 == other.dirs.1
                    && other.cond.map(|c| op.text(c)) == cond
                    && self.node_covers(m, on, sg, inl.set)
            }
            _ => false,
        };
        self.plan.children(n).any(|m| self.in_piece(m, sg, &found))
    }

    /// Spread `sp` (no directives) is right below node `n`: one of the same fragment, no
    /// directives either, has all of its selection
    fn spread_covered(&self, n: u32, sg: Option<SubgraphId>, sp: u32) -> bool {
        let op = self.op;
        let s = &op.spreads[sp as usize];
        if s.dirs.0 != s.dirs.1 {
            return false;
        }
        let set = op.frags[s.frag as usize].set;
        let found = |m: u32, sg| match self.plan.nodes[m as usize].kind {
            SelectionKind::Spread(v, other) => {
                let o = &op.spreads[other as usize];
                let x = &self.plan.variants[v as usize];
                o.frag == s.frag && o.dirs.0 == o.dirs.1 && self.node_covers(x.root, x.ty, sg, set)
            }
            _ => false,
        };
        self.plan.children(n).any(|m| self.in_piece(m, sg, &found))
    }

    /// `found` for node `m` of subgraph `sg`, or for what's in it when it's a shared or
    /// split-off piece (read from another subgraph: not known which here)
    fn in_piece(
        &self,
        m: u32,
        sg: Option<SubgraphId>,
        found: &dyn Fn(u32, Option<SubgraphId>) -> bool,
    ) -> bool {
        match self.plan.nodes[m as usize].kind {
            SelectionKind::Shared(r, _) => {
                self.plan.children(r).any(|c| self.in_piece(c, sg, found))
            }
            SelectionKind::Unit(r, _) => {
                self.plan.children(r).any(|c| self.in_piece(c, None, found))
            }
            _ => found(m, sg),
        }
    }

    /// Field node `n` is written with `fid`'s whole selection
    fn same_subtree(&self, n: u32, fid: u32) -> bool {
        let full = self.op.fields[fid as usize].subtree_signature;
        matches!(self.plan.nodes[n as usize].kind,
            SelectionKind::Field(x) if self.op.fields[x as usize].subtree_signature == full)
    }

    /// Is a field of a `... @defer` fragment fetched again, apart: when
    /// this subgraph can key the position, and the primary doesn't have it
    /// anyway (`stays`). Positions it can't key keep their fields.
    #[cold]
    #[inline(never)]
    pub(super) fn forced(&mut self, c: SelectionContext, fid: u32, fd: u32) -> bool {
        c.defer != NONE
            && !self.stays(c, fid, fd)
            && !self.has_here(c.node, c.ty, fid)
            && self.key_here(c, c.ty, c.sg).is_some()
    }

    /// Part `b` is the primary, the current block or a block it's in
    pub(super) fn part_or_enclosing(&self, b: u32) -> bool {
        let mut cur = self.defer_walk.cur;
        loop {
            if cur == b {
                return true;
            }
            if cur == NONE {
                return false;
            }
            cur = self.plan.defers[cur as usize].parent;
        }
    }

    /// Does `node` hold field `fid` in a selection planned once for type `ty`, its whole
    /// selection the same? Then a deferred copy reads that one
    pub(super) fn in_shared(&self, node: u32, ty: TypeId, fid: u32) -> bool {
        let full = self.op.fields[fid as usize].subtree_signature;
        self.plan
            .children(node)
            .any(|n| match self.plan.nodes[n as usize].kind {
                SelectionKind::Shared(r, t) if t == ty => self.plan.children(r).any(|x| {
                    matches!(self.plan.nodes[x as usize].kind,
                    SelectionKind::Field(f) if self.op.fields[f as usize].subtree_signature == full)
                }),
                _ => false,
            })
    }

    /// Does `node` hold field `fid` already, its whole selection the same (written outside a
    /// `... @defer`)? Then the deferred copy is in the first part anyway. One written after
    /// the fragment isn't in `node` yet: then it's looked up in the written selection
    pub(super) fn has_here(&mut self, node: u32, ty: TypeId, fid: u32) -> bool {
        let op = self.op;
        let full = op.fields[fid as usize].subtree_signature;
        let same = |x: u32| op.fields[x as usize].subtree_signature == full;
        if self.in_shared(node, ty, fid)
            || self.plan.children(node).any(
                |n| matches!(self.plan.nodes[n as usize].kind, SelectionKind::Field(x) if same(x)),
            )
        {
            return true;
        }
        // right in every selection the fragment is written in, not masked
        let links = self.set_links.get_or_insert_with(|| SetLinks::new(op));
        let (mut frags, mut sets) = (Vec::new(), Vec::new());
        links.up(links.field_in[fid as usize], &mut frags, &mut sets);
        !sets.is_empty()
            && sets.iter().all(|&set| {
                op.set(set).iter().any(
                    |sel| matches!(*sel, Sel::Field(x) if x != fid && same(x) && !op.masked(x)),
                )
            })
    }

    /// A spread in a `... @defer` fragment (or deferred itself): its body is
    /// walked right here, so its fields are fetched apart too. False when
    /// its condition picks between abstract types (planned as usual).
    #[cold]
    #[inline(never)]
    pub(super) fn defer_spread(&mut self, c: SelectionContext, sid: u32, t: TypeId) -> bool {
        let set = self.op.frags[self.op.spreads[sid as usize].frag as usize].set;
        match self.applies(c, t, set) {
            Apply::Skip => {}
            // a fragment narrowing an abstract place (`...F` on `User` or `Named` at a `Node`):
            // deferred under `... on F's type`, like the inline fragment would be
            Apply::Plain(ty) if t != c.ty => {
                let node = self.get_or_append_child(c.node, SelectionKind::On(t));
                let outer = if self.s.is_object(t) { t } else { c.outer };
                let (root_obj, on) = (self.root_of(c, ty), self.branch_on(c, t));
                self.walk_set(
                    SelectionContext {
                        under: self.under(t, ty),
                        node,
                        ty,
                        outer,
                        root_obj,
                        on,
                        ..c
                    },
                    set,
                );
            }
            Apply::Plain(_) => self.walk_set(c, set),
            Apply::Direct(o) => {
                let node = if o == c.ty {
                    c.node
                } else {
                    self.get_or_append_child(c.node, SelectionKind::On(o))
                };
                self.walk_set(
                    SelectionContext {
                        node,
                        ty: o,
                        outer: o,
                        ..c
                    },
                    set,
                );
            }
            Apply::Split(objs) => {
                for o in objs {
                    let node = self.get_or_append_child(c.node, SelectionKind::On(o));
                    self.walk_set(
                        SelectionContext {
                            node,
                            ty: o,
                            outer: o,
                            under: NONE,
                            ..c
                        },
                        set,
                    );
                }
            }
        }
        true
    }

    /// A field of a `... @defer` fragment the primary fetch has anyway (a
    /// field of the key it's fetched again by), or only through @provides
    /// (fetching it again wouldn't resolve it): selected right here.
    #[cold]
    #[inline(never)]
    fn stays(&self, c: SelectionContext, fid: u32, fd: u32) -> bool {
        let s = self.s;
        if !s.owns(fd, c.sg) {
            return true;
        }
        let f = &self.op.fields[fid as usize];
        if f.set != NONE && self.all_elsewhere(c.sg, s.fields[fd as usize].ret, f.set) {
            return true;
        }
        let Some(k) = self.key_here(c, c.ty, c.sg) else {
            return false;
        };
        f.set == NONE
            && f.args.0 == f.args.1
            && s.ty(c.ty).keys[k as usize]
                .sel
                .fields
                .iter()
                .any(|(n, sub)| *n == f.name && sub.fields.is_empty())
    }

    /// Can subgraph `sg` get every field of `set` at `t`: its own, or from an owner it can
    /// jump to with a key it selects (or gets through another subgraph), all the way down? A fragment goes by its own type
    ///
    /// Answered once per place: a fragment spread twice in each of a chain of fragments would
    /// be walked twice as often at every level.
    fn reach(&self, sg: SubgraphId, t: TypeId, set: u32) -> bool {
        let key = (sg, t, set);
        if let Some(&known) = self.defer_walk.reached.borrow().get(&key) {
            return known;
        }
        let reached = self.reach_set(sg, t, set);
        self.defer_walk.reached.borrow_mut().insert(key, reached);
        reached
    }

    /// `reach`, worked out
    fn reach_set(&self, sg: SubgraphId, t: TypeId, set: u32) -> bool {
        let (s, op) = (self.s, self.op);
        op.set(set).iter().all(|&sel| match sel {
            Sel::Field(fid) => {
                let f = &op.fields[fid as usize];
                if f.name == s.typename {
                    return true;
                }
                let Some(fd) = s.field(t, f.name) else {
                    return false;
                };
                let r = s.fields[fd as usize].ret;
                let below = |g| f.set == NONE || self.reach(g, r, f.set);
                if s.owns(fd, sg) && below(sg) {
                    return true;
                }
                // else another owner, through a key it selects, or one whose fields other
                // subgraphs give (a hop). Even when `sg` has the field: the rest may be elsewhere
                let keyed = s.owners(fd).iter().any(|&o| {
                    if o == sg {
                        return false;
                    }
                    let keyed =
                        self.key_for(t, o, sg).is_some() || self.hop_key(t, t, &[o], sg).is_some();
                    keyed && below(o)
                });
                // or an interface object's field (`credit` of `Account` for a `Guest`), through
                // the interface's key
                keyed
                    || self.via_iobj(t, f.name).is_some_and(|(i, fi)| {
                        let r = s.fields[fi as usize].ret;
                        s.owners(fi).iter().any(|&o| {
                            o != sg
                                && self.key_for(i, o, sg).is_some()
                                && (f.set == NONE || self.reach(o, r, f.set))
                        })
                    })
            }
            Sel::Inline(i) => {
                let inl = &op.inlines[i as usize];
                self.reach_frag(sg, t, inl.cond, inl.set)
            }
            Sel::Spread(sp) => {
                let fr = &op.frags[op.spreads[sp as usize].frag as usize];
                self.reach_frag(sg, t, Some(fr.cond), fr.set)
            }
        })
    }

    fn reach_frag(&self, sg: SubgraphId, t: TypeId, cond: Option<Span>, set: u32) -> bool {
        let t = match cond {
            Some(cs) => match self.s.type_by_name(self.op.text(cs)) {
                Some(c) => c,
                None => return false,
            },
            None => t,
        };
        // an object type `sg` doesn't have: it never sends one here, nothing to get
        if self.s.is_object(t) && !self.s.in_sg(t, sg) {
            return true;
        }
        self.reach(sg, t, set)
    }

    /// Is nothing in `set` on object `t` for `sg` but its key? Then the field
    /// stays for the keys and what's below is fetched in the block anyway.
    fn all_elsewhere(&self, sg: SubgraphId, t: TypeId, set: u32) -> bool {
        let s = self.s;
        if !s.is_object(t) {
            return false;
        }
        let Some(k) = self.key_for(t, sg, sg) else {
            return false;
        };
        let key = &s.ty(t).keys[k as usize].sel;
        self.op.set(set).iter().all(|sel| {
            let Sel::Field(fid) = *sel else { return false };
            let f = &self.op.fields[fid as usize];
            f.name == s.typename
                || s.field(t, f.name).is_some_and(|x| !s.owns(x, sg))
                || (f.set == NONE
                    && key
                        .fields
                        .iter()
                        .any(|(n, sub)| *n == f.name && sub.fields.is_empty()))
        })
    }

    /// The entity fetch for a field of a `... @defer` fragment: in the block
    /// for that fragment at this path, apart from the fetches outside it.
    #[cold]
    #[inline(never)]
    pub(super) fn defer_fetch(&mut self, c: SelectionContext, e: &Escape) -> u32 {
        let b = self.block(c, e);
        // fetches made for it (providers of required fields too) go to the block
        let prev = std::mem::replace(&mut self.defer_walk.cur, b);
        let f = if e.req {
            self.requires_fetch(c, e)
        } else if e.hop {
            self.hop_fetch(c, e)
        } else {
            self.entity_fetch(e.sg, e.rel, c.fetch, false)
        };
        self.defer_walk.cur = prev;
        f
    }

    /// The block of the `... @defer` `e` comes from, made at `e`'s place when it's the first
    fn block(&mut self, c: SelectionContext, e: &Escape) -> u32 {
        let parent = self.plan.fetches[c.fetch as usize].defer;
        let key = self.defer_walk.key(e.defer, parent);
        let b = *self
            .defer_walk
            .ids
            .entry(key)
            .or_insert(self.plan.defers.len() as u32);
        if b as usize == self.plan.defers.len() {
            self.plan.defers.push(Defer {
                inline: e.defer,
                path: e.rel,
                parent,
            });
        }
        b
    }

    /// A deferred field another part's entity fetch at `e`'s place selects already (same
    /// response key, name, arguments and directives) with items the subgraph can key: the
    /// field is planned in there as `field { … }` and the deferred stuff below it goes to the
    /// block by the items' key. A second copy of a list would be laid over the first by
    /// position, and the subgraph doesn't have to send the items in the same order twice.
    /// That fetch is the primary part's, else the first sibling `... @defer`'s that has it
    /// (the block then waits for it too, see `Plan::defer_reads`)
    #[cold]
    #[inline(never)]
    pub(super) fn defer_in_primary(&mut self, c: SelectionContext, e: &Escape) -> bool {
        // only the owner has to be unconditional: the reader's conditions (`@defer(if: $v)`
        // too) go along with what's planned below the owner's field. A list with `@requires`
        // too: the owner's fetch got what it needs. Same for a key that comes through another
        // subgraph first: the owner's fetch is past that hop already
        if e.multi {
            return false;
        }
        let ItemKind::Field(fid) = e.field.kind() else {
            return false;
        };
        let (s, op) = (self.s, self.op);
        let f = &op.fields[fid as usize];
        if f.set == NONE {
            return false;
        }
        // items with no key too, interfaces and unions too: what can't be keyed is selected
        // right in the owner's field (still deferred, the response is split by the operation),
        // as long as this subgraph gets all of it: else the usual deferred fetch, where what
        // it lacks goes up to the parent's key
        let Some(fd) = s.field(e.ty, f.name) else {
            return false;
        };
        if !self.reach(e.sg, s.fields[fd as usize].ret, f.set) {
            return false;
        }
        let path = self.fetch_path(e.rel);
        let Some((pf, node, field, on)) = self.list_owner(c, e, path, fid) else {
            return false;
        };
        // a `@requires` or hop fetch there for other objects only: what they need isn't
        // added here, the field is planned the usual way
        if pf != c.fetch
            && (e.req || e.hop)
            && !(self.has_objects(pf, e) && self.inputs_here(pf, c, e))
        {
            return false;
        }
        // the block sits where the `... @defer` is, not at the items
        let b = self.block(c, e);
        if self.plan.fetches[pf as usize].defer != self.plan.fetches[c.fetch as usize].defer {
            self.plan.defer_reads.push((b, pf));
        }
        // an entity fetch there for other objects only (`... on Guest` next to this
        // `... on Admin`, one entity type): these go in too, and the field runs for them
        if pf != c.fetch && !e.req && !e.hop {
            self.widen_noted(pf, e.rel);
            self.add_rep(pf, e.ty, e.key, NONE, e.at);
            let (unit, _) = self.escape_unit(e.field, e.sg, e.ty);
            if (e.at != NONE || !self.plan.unit_objs.is_empty()) && self.s.is_abstract(e.ty) {
                self.note_unit_objs(node, unit, e.at);
            }
        }
        // what's below the field now reads the items this fetch got, it mustn't move
        set_bit(&mut self.branches.unsplit, pf);
        // spelled another way (an alias the same as the name): still that field
        self.at_node.add_field(node, f.field_signature, field);
        let dc = SelectionContext {
            defer: e.defer,
            conds: e.conds,
            ..SelectionContext::new(e.sg, pf, node, e.ty, e.rel)
        };
        // what goes below it into fetches of `pf`'s part is read by block `b` too
        let reader = self.defer_walk.reader;
        if self.plan.fetches[pf as usize].defer != self.plan.fetches[c.fetch as usize].defer {
            self.defer_walk.reader = b;
        }
        let mark = self.pending_keys.len();
        // the owner's field can sit in a piece other places share, or in a unit
        self.defer_walk.wrote_in_piece = true;
        // the owner's field can return a wider type (`box: Box` of `Node`, here it's `box: Big`
        // of `Car`), without the fields selected here
        let ret = self.ret_in(fd, e.sg);
        let held = s.field(on, f.name).map(|x| self.ret_in(x, e.sg));
        let narrow = held.is_some_and(|held| {
            !self.selectable_on(
                held,
                ret,
                e.sg,
                Place {
                    prov: NONE,
                    defer: true,
                },
                f.set,
                &mut SmallSet::new(),
            )
        });
        self.defer_walk.within.push((e.rel, e.ty));
        self.defer_below(dc, fid, narrow);
        self.defer_walk.within.pop();
        self.finish_pending(mark);
        self.defer_walk.reader = reader;
        true
    }

    /// `piece` (root node, escapes) as it can go below `node`. Pieces, units and fragment
    /// variants are planned once and referenced, and `defer_in_primary` adds to a field inside
    /// one. When what it adds holds that same piece again (`related { nodes { ...Card } }` below
    /// the `related` in `Card`), the reference would close a loop, a selection without an end.
    /// Then `plan` plans the piece again without any of the ones planned so far. Nothing leads
    /// from the copy to `node`, so the selection stays finite.
    ///
    /// Only a node in a finished piece can close a loop, so the other places that attach one
    /// don't ask: a piece still being planned isn't referenced yet, and nothing references a
    /// fetch's own root. A fragment variant is never put in a finished piece: what
    /// `defer_in_primary` adds is deferred, and there `defer_spread` writes the fragment out.
    /// `plan` works on a piece of its own too, so planning a copy doesn't make another.
    #[cold]
    #[inline(never)]
    pub(super) fn without_loop(
        &mut self,
        node: u32,
        piece: (u32, (u32, u32)),
        plan: impl FnOnce(&mut Self) -> (u32, (u32, u32)),
    ) -> (u32, (u32, u32)) {
        if let Some(&copy) = self.defer_walk.copies.get(&(node, piece.0)) {
            return copy;
        }
        if !self.leads_to(piece.0, node) {
            return piece;
        }
        let planned = std::mem::take(&mut self.planned);
        let copy = plan(self);
        self.planned = planned;
        self.defer_walk.copies.insert((node, piece.0), copy);
        copy
    }

    /// Is `node` in the selection below `root`, through the pieces it references?
    fn leads_to(&self, root: u32, node: u32) -> bool {
        let mut seen = FxSet::default();
        let mut todo = vec![root];
        while let Some(n) = todo.pop() {
            if n == node {
                return true;
            }
            for c in self.plan.children(n) {
                let next = match self.plan.nodes[c as usize].kind {
                    SelectionKind::Shared(r, _) | SelectionKind::Unit(r, _) => r,
                    SelectionKind::Spread(v, _) => self.plan.variants[v as usize].root,
                    // only a piece can be reached twice
                    _ => {
                        todo.push(c);
                        continue;
                    }
                };
                if seen.insert(next) {
                    todo.push(next);
                }
            }
        }
        false
    }

    /// Can `set`, planned for type `ty`, be written right in a selection on type `held` of
    /// `sg`? Its fields, and the key for what other subgraphs have, are fields of `held` then.
    /// `at`: what else is known of the place. `seen`: places looked at already, a fragment can be
    /// spread many times
    pub(super) fn selectable_on(
        &self,
        held: TypeId,
        ty: TypeId,
        sg: SubgraphId,
        at: Place,
        set: u32,
        seen: &mut SmallSet<(TypeId, TypeId, u32)>,
    ) -> bool {
        let (s, op) = (self.s, self.op);
        if held == ty || set == NONE || !seen.insert((held, ty, set)) {
            return true;
        }
        let has = |name| s.field(held, name).filter(|&x| s.owns(x, sg));
        // does `held` have the keys for what's fetched apart? the same for every field
        let mut keyed = None;
        op.set(set).iter().all(|&sel| match sel {
            Sel::Field(fid) => {
                let f = &op.fields[fid as usize];
                let Some(fd) = s.field(ty, f.name) else {
                    return true;
                };
                if s.owns(fd, sg) || self.provided(at.prov, ty, f.name).is_some() {
                    return has(f.name).is_some_and(|x| {
                        let (held, ty) = (self.ret_in(x, sg), self.ret_in(fd, sg));
                        self.selectable_on(held, ty, sg, Place { prov: NONE, ..at }, f.set, seen)
                    });
                }
                // an interface's field `sg` doesn't have is selected under each object's type
                !s.is_object(ty)
                    || *keyed.get_or_insert_with(|| {
                        s.ty(ty).keys.iter().filter(|k| k.sg != sg).all(|k| {
                            k.sel.fields.iter().all(|(n, _)| has(*n).is_some())
                                || !self.key_selectable(ty, &k.sel, sg)
                        })
                    })
            }
            // a condition stays where it's written
            Sel::Inline(i) => {
                let i = &op.inlines[i as usize];
                i.cond.is_some() || self.selectable_on(held, ty, sg, at, i.set, seen)
            }
            // so does a fragment's, but a deferred one is written out (see `defer_spread`)
            Sel::Spread(sp) => {
                let fr = &op.frags[op.spreads[sp as usize].frag as usize];
                !at.defer
                    || s.type_by_name(op.text(fr.cond)) != Some(ty)
                    || self.selectable_on(held, ty, sg, at, fr.set, seen)
            }
        })
    }

    /// `SelectionContext::under` for what's written under `... on t` for a `ty`
    pub(super) fn under(&self, t: TypeId, ty: TypeId) -> TypeId {
        if self.defer && t != ty && self.s.is_object(ty) {
            t
        } else {
            NONE
        }
    }

    /// The type `c`'s node is written on, as far as `key` of `ty` goes (and what `req`, a field of
    /// `to`, requires): the interface when it doesn't have them, so they go under `... on` the
    /// object there
    #[inline]
    pub(super) fn keyed_on(
        &self,
        c: SelectionContext,
        ty: TypeId,
        key: u32,
        req: Option<(u32, SubgraphId)>,
    ) -> TypeId {
        if c.under == NONE {
            return c.ty;
        }
        self.keyed_under(c, ty, key, req)
    }

    /// `keyed_on` for an object's fields written under `... on` an interface
    #[cold]
    #[inline(never)]
    fn keyed_under(
        &self,
        c: SelectionContext,
        ty: TypeId,
        key: u32,
        req: Option<(u32, SubgraphId)>,
    ) -> TypeId {
        let s = self.s;
        let has = |sel: &KeySel| {
            let mut fields = sel.fields.iter();
            fields.all(|(n, _)| s.field(c.under, *n).is_some_and(|x| s.owns(x, c.sg)))
        };
        let required = req.and_then(|req| s.requires.get(&req));
        if has(&s.ty(ty).keys[key as usize].sel) && required.is_none_or(has) {
            c.ty
        } else {
            c.under
        }
    }

    /// (fetch, node, field node, type the field is selected on) of `fid`'s list at `e`'s place:
    /// in the part's entity fetch, else in the first sibling block's that has it
    fn list_owner(
        &mut self,
        c: SelectionContext,
        e: &Escape,
        path: u32,
        fid: u32,
    ) -> Option<(u32, u32, u32, TypeId)> {
        // the list is in the parent's own fetch already
        if e.sg == c.sg {
            if let Some(found) = self.local_list(c, e.rel, e.ty, fid) {
                return Some(found);
            }
        }
        let part = self.plan.fetches[c.fetch as usize].defer;
        if let Some(found) = self
            .part_fetches(e.sg, path, c.fetch)
            .filter(|&f| self.plan.fetches[f as usize].defer == part)
            .find_map(|f| self.primary_parent(f, e.ty, fid))
        {
            return Some(found);
        }
        let own = self
            .defer_walk
            .ids
            .get(&self.defer_walk.key(e.defer, part))
            .copied();
        (0..self.plan.defers.len() as u32)
            .filter(|&b| Some(b) != own && self.plan.defers[b as usize].parent == part)
            .flat_map(|b| self.block_fetches(b, e.sg, path))
            .filter(|&f| self.plan.fetches[f as usize].parent == c.fetch)
            .find_map(|f| self.primary_parent(f, e.ty, fid))
    }

    /// The entity fetches of `sg` at `path` below `parent` outside any block: the plain one,
    /// then the ones for `@requires` fields (see `req_fetch`)
    fn part_fetches(
        &self,
        sg: SubgraphId,
        path: u32,
        parent: u32,
    ) -> impl Iterator<Item = u32> + '_ {
        let plain = self.made.plain(sg, path, parent);
        let req = (0..).map_while(move |v| self.made.entity(sg, path, parent, Nth::new(true, v)));
        plain.into_iter().chain(req)
    }

    /// Block `b`'s entity fetches of `sg` at `path`: the plain one, then the ones for
    /// `@requires` fields and hop keys (see `block_fetch`)
    fn block_fetches(&self, b: u32, sg: SubgraphId, path: u32) -> impl Iterator<Item = u32> + '_ {
        let get = move |nth| {
            let key = BlockKey {
                block: b,
                sg,
                path,
                nth,
            };
            self.made.blocks.get(&key).copied()
        };
        let req = (0..).map_while(move |v| get(Nth::new(true, v)));
        get(Nth::PLAIN).into_iter().chain(req)
    }

    /// `node`, the shared pieces right in it, and the fragments and type conditions in it
    /// that always apply to a `place` object (no directives, a type that covers it), and so on
    /// down, each with its type (`node` is on `ty`). Each once: a fragment can be spread by many
    /// others
    fn level(&self, node: u32, ty: TypeId, place: TypeId, out: &mut Vec<(u32, TypeId)>) {
        if out.iter().any(|&(n, _)| n == node) {
            return;
        }
        out.push((node, ty));
        for n in self.plan.children(node) {
            match self.plan.nodes[n as usize].kind {
                SelectionKind::Shared(r, _) => self.level(r, ty, place, out),
                SelectionKind::On(t) if self.covers(t, place) => self.level(n, t, place, out),
                SelectionKind::Inline(iid) => {
                    let i = &self.op.inlines[iid as usize];
                    if i.dirs.0 != i.dirs.1 {
                        continue;
                    }
                    let t = i.cond.and_then(|cs| self.s.type_by_name(self.op.text(cs)));
                    if t.is_none_or(|t| self.covers(t, place)) {
                        self.level(n, t.unwrap_or(ty), place, out);
                    }
                }
                SelectionKind::Spread(v, sid) => {
                    let sp = &self.op.spreads[sid as usize];
                    let written = self.op.frags[sp.frag as usize].cond;
                    let t = self.s.type_by_name(self.op.text(written));
                    if let Some(t) = t.filter(|&t| sp.dirs.0 == sp.dirs.1 && self.covers(t, place))
                    {
                        self.level(self.plan.variants[v as usize].root, t, place, out);
                    }
                }
                _ => {}
            }
        }
    }

    /// Is every `place` object a `t`? `place` can be an interface too: then all its objects
    fn covers(&self, t: TypeId, place: TypeId) -> bool {
        if t == place {
            return true;
        }
        let (all, objs) = (self.s.possible_all(t), self.s.possible_all(place));
        !objs.is_empty() && objs.iter().all(|o| all.contains(o))
    }

    /// The child of `level(node, ty, place)` that `pick` matches: (its node there, the child,
    /// the type it's selected on)
    fn find_in_level(
        &self,
        node: u32,
        ty: TypeId,
        place: TypeId,
        pick: impl Fn(u32) -> bool,
    ) -> Option<(u32, u32, TypeId)> {
        let mut nodes = Vec::new();
        self.level(node, ty, place, &mut nodes);
        nodes.into_iter().find_map(|(n, on)| {
            self.plan
                .children(n)
                .find(|&x| match self.plan.nodes[x as usize].kind {
                    SelectionKind::Field(y) | SelectionKind::Typed(y, _) => pick(y),
                    _ => false,
                })
                .map(|x| (n, x, on))
        })
    }

    /// `list_owner` for a list right in the selection at `rel` (or a shared piece of it, or a
    /// fragment that always applies to a `place` object), unconditionally. Replaying a shared piece keeps the context of the field it's in, the escape can sit
    /// deeper: then it's looked up from `c`'s node down
    fn local_list(
        &mut self,
        c: SelectionContext,
        rel: u32,
        place: TypeId,
        fid: u32,
    ) -> Option<(u32, u32, u32, TypeId)> {
        let paths = &self.plan.paths;
        let (have, want) = (paths.segments(c.path), paths.segments(rel));
        if want.len() < have.len()
            || want[..have.len()]
                .iter()
                .zip(&have)
                .any(|(w, h)| w.0 != h.0)
        {
            return None;
        }
        let (want, mut tried) = (&want[have.len()..], SmallSet::new());
        let (n, x, on) = self.list_below(c.node, (c.ty, c.ty), want, place, fid, &mut tried)?;
        Some((c.fetch, n, x, on))
    }

    /// `local_list` from `node` (of type `ty`, `written` where it's selected: `Car`'s `box: Big`
    /// can be in `Node`'s `box: Box`) down the path `want`. Plain field nodes only (no `@include`), through fragments that always apply. Every field with the key is
    /// tried, a later copy of the parent can be the one with the list. `tried`: (node, steps
    /// left, type) looked at so far. The first list found ends the search, so a place reached
    /// again has none. Out of time the answer doesn't matter, the plan is thrown away
    fn list_below(
        &mut self,
        node: u32,
        (ty, written): (TypeId, TypeId),
        want: &[(u32, u8, TypeId)],
        place: TypeId,
        fid: u32,
        tried: &mut SmallSet<(u32, usize, TypeId)>,
    ) -> Option<(u32, u32, TypeId)> {
        if !tried.insert((node, want.len(), ty)) {
            return None;
        }
        if self.late || tried.len() & 1023 == 0 && self.past_deadline() {
            return None;
        }
        self.plan.stats.searched += 1;
        let Some((&(key, _, on), rest)) = want.split_first() else {
            return self.find_in_level(node, written, place, |y| self.same_written(y, fid));
        };
        let (s, op) = (self.s, self.op);
        // the type a fragment on this level must cover: the one the field is selected under
        let here = if on != NONE { on } else { ty };
        let mut nodes = Vec::new();
        self.level(node, written, here, &mut nodes);
        self.plan.stats.searched += nodes.len();
        let mut steps = Vec::new();
        for (n, on) in nodes {
            for x in self.plan.children(n) {
                let (SelectionKind::Field(y) | SelectionKind::Typed(y, _)) =
                    self.plan.nodes[x as usize].kind
                else {
                    continue;
                };
                // a field with its own `@include`/`@skip` may not be there at all: not a step
                let f = &op.fields[y as usize];
                if f.key != key || f.dirs.0 != f.dirs.1 {
                    continue;
                }
                // not known: no fragment below covers it, only shared pieces count
                let ret = |t| {
                    s.field(t, f.name)
                        .map_or(NONE, |fd| s.fields[fd as usize].ret)
                };
                steps.push((x, (ret(here), ret(on))));
            }
        }
        steps
            .into_iter()
            .find_map(|(x, types)| self.list_below(x, types, rest, place, fid, tried))
    }

    /// (f, node, field node, `ty`): the node in fetch `f` under `...on ty` (or a unit placed there)
    /// that holds the same field as `fid`, unconditionally
    fn primary_parent(&self, f: u32, ty: TypeId, fid: u32) -> Option<(u32, u32, u32, TypeId)> {
        let root = self.plan.fetches[f as usize].root;
        let on = self.plan.children(root).find(
            |&n| matches!(self.plan.nodes[n as usize].kind, SelectionKind::On(t) if t == ty),
        )?;
        let units = self
            .plan
            .children(on)
            .filter_map(|n| match self.plan.nodes[n as usize].kind {
                SelectionKind::Unit(u, _) => Some(u),
                _ => None,
            });
        std::iter::once(on).chain(units).find_map(|n| {
            self.plan
                .children(n)
                .find(|&x| match self.plan.nodes[x as usize].kind {
                    SelectionKind::Field(y) | SelectionKind::Typed(y, _) => {
                        self.same_written(y, fid)
                    }
                    _ => false,
                })
                .map(|x| (f, n, x, ty))
        })
    }

    /// Does the entity fetch of `c`'s part at `e`'s place have `e`'s field already (written
    /// outside the `... @defer` too)? Then the deferred copy needs no fetch of its own
    #[cold]
    #[inline(never)]
    pub(super) fn fetched_apart(&mut self, c: SelectionContext, e: &Escape) -> bool {
        // the part has it unconditionally: a condition on the deferred copy changes nothing
        // a hop fetch may be there for other objects only, and their keys aren't added
        // here: the deferred copy gets its own fetch
        if e.multi || e.hop {
            return false;
        }
        let path = self.fetch_path(e.rel);
        let part = self.plan.fetches[c.fetch as usize].defer;
        let in_part = |f: &u32| self.plan.fetches[*f as usize].defer == part;
        if !self.part_fetches(e.sg, path, c.fetch).any(|f| in_part(&f)) {
            return false;
        }
        let (unit, range) = self.escape_unit(e.field, e.sg, e.ty);
        let in_part = |f: &u32| self.plan.fetches[*f as usize].defer == part;
        // right in `... on T`, or below conditions the deferred copy is under too
        let conds = self.cond_list(e.conds);
        let found = self.part_fetches(e.sg, path, c.fetch).filter(in_part).find_map(|f| {
            let root = self.plan.fetches[f as usize].root;
            let mut n = self
                .plan
                .children(root)
                .find(|&n| matches!(self.plan.nodes[n as usize].kind, SelectionKind::On(t) if t == e.ty))?;
            let mut conds = conds.iter();
            loop {
                if self.at_node.has_unit(n, unit) {
                    return Some((f, n));
                }
                n = self.cond_child(n, *conds.next()?)?;
            }
        });
        let Some((f, n)) = found else {
            return false;
        };
        // a `@requires` fetch: what the objects need isn't added here, so only one that has
        // them already (the same field right next to the `... @defer`)
        if e.req && !(self.has_objects(f, e) && self.inputs_here(f, c, e)) {
            return false;
        }
        let reader = self.defer_walk.reader;
        if reader != NONE && !self.plan.defer_reads.contains(&(reader, f)) {
            self.plan.defer_reads.push((reader, f));
        }
        if e.req {
            return true;
        }
        // it may be there for other objects only (`... on Guest` next to this `... on Admin`,
        // one entity type, or under another union member): these go in too, and the field
        // runs for them
        self.widen_noted(f, e.rel);
        self.add_rep(f, e.ty, e.key, NONE, e.at);
        if (e.at != NONE || !self.plan.unit_objs.is_empty()) && self.s.is_abstract(e.ty) {
            self.note_unit_objs(n, unit, e.at);
        }
        // a split per branch would keep the field for the branch written outside the
        // `... @defer` only, and these objects would never get it
        set_bit(&mut self.branches.unsplit, f);
        // the fetches below it may be for the first type condition only
        let first = self.at_node.unit(n, unit).map_or(NONE, |at| *at);
        if first != NONE && first & Replays::SPAN != 0 {
            let ec = SelectionContext::new(e.sg, f, n, e.ty, e.rel);
            let from = self.replays.spans[(first & !Replays::SPAN) as usize].path;
            let path = self.path_within(e.rel);
            let covered = self.plan.paths.covers(self.s, from, path);
            self.unit_again(ec, unit, range, e, first, covered);
        }
        true
    }

    /// Fetch `f`, placed for `e`, may need fields from others (`@requires`, `@fromContext`):
    /// they were asked for here, see `inputs_here`
    #[cold]
    #[inline(never)]
    pub(super) fn note_inputs(&mut self, f: u32, c: SelectionContext, e: &Escape) {
        if self.plan.fetches[f as usize].has_requires || !self.s.ctx_args.is_empty() {
            self.branches.inputs.push(InputsAt {
                fetch: f,
                parent: c.fetch,
                ty: c.ty,
                path: e.rel,
                conds: e.conds,
            });
        }
    }

    /// Is what `f` gets from other fetches there for `e`'s objects too? Next to another type's unit
    /// (`... on Cat { bed { cost } }`, `... on Dog { bed { ... @defer { cost } } }`) the path is the
    /// same, but it was asked for below the `Cat`s only
    fn inputs_here(&self, f: u32, c: SelectionContext, e: &Escape) -> bool {
        // below a field another part has: it was asked for there
        if self.cur_unit == NONE || !self.defer_walk.within.is_empty() {
            return true;
        }
        if self.plan.fetches[f as usize].extra_dependencies.is_empty() {
            return true;
        }
        let conds = self.cond_list(e.conds);
        let known = |a: &Guard| conds.iter().any(|&b| self.same_guard(*a, b));
        let mut asked = self.branches.inputs.iter();
        asked.any(|x| {
            (x.fetch, x.parent) == (f, c.fetch)
                && self.s.covers(x.ty, c.ty)
                && self.plan.paths.covers(self.s, x.path, e.rel)
                && self.cond_list(x.conds).iter().all(known)
        }) || self.inputs_have_keys(f, c, e)
    }

    /// Are the keys `f`'s other fetches start with part of `e`'s own key? That one is written for
    /// each of `e`'s objects
    fn inputs_have_keys(&self, f: u32, c: SelectionContext, e: &Escape) -> bool {
        let s = self.s;
        let key = &s.ty(e.ty).keys[e.key as usize].sel;
        let deps = &self.plan.fetches[f as usize].extra_dependencies;
        deps.iter().all(|&d| {
            let d = &self.plan.fetches[d as usize];
            // below another one of them: that one's keys count
            if d.parent != c.fetch {
                return deps.contains(&d.parent);
            }
            let Some((ty, written)) = self.key_part(e, key, d.path) else {
                return false;
            };
            // the type's name isn't written: it's known for an object type only
            let has_key = |r: &RepresentationPlan| {
                r.ty == ty && covers(written, &s.ty(ty).keys[r.key as usize].sel)
            };
            s.is_object(ty) && d.reps.iter().all(has_key)
        })
    }

    /// The part of `key`, `e`'s, that's at `path`, and the type there
    fn key_part<'a>(&self, e: &Escape, key: &'a KeySel, path: u32) -> Option<(TypeId, &'a KeySel)> {
        let paths = &self.plan.paths;
        if paths.plain[path as usize] == paths.plain[e.rel as usize] {
            return Some((e.ty, key));
        }
        if path == 0 {
            return None;
        }
        let (parent, segment, ..) = paths.nodes[path as usize];
        let (ty, key) = self.key_part(e, key, parent)?;
        let segment = self.plan.key_name(segment);
        let mut fields = key.fields.iter();
        let (name, key) = fields.find(|(n, _)| self.plan.added_key(*n, "") == segment)?;
        let field = self.s.field(ty, *name)?;
        Some((self.s.fields[field as usize].ret, key))
    }

    /// `path` with the types it's for. One from below a field another part has doesn't say them.
    fn path_within(&mut self, mut path: u32) -> u32 {
        for &(at, ty) in self.defer_walk.within.iter().rev() {
            path = self.plan.paths.with_on(path, at, ty);
        }
        path
    }

    /// Is `path`, from below a field another part has, for objects at `branch` only?
    pub(super) fn in_branch(&mut self, branch: u32, path: u32) -> bool {
        if self.defer_walk.within.is_empty() {
            return false;
        }
        let path = self.path_within(path);
        self.plan.paths.covers(self.s, branch, path)
    }

    /// Does `@requires` or hop fetch `f` have `e`'s objects at `e`'s very place already (with
    /// what they need)? Then `e`'s field can go in there as is
    fn has_objects(&self, f: u32, e: &Escape) -> bool {
        let fetch = &self.plan.fetches[f as usize];
        let at = if e.at == e.ty { NONE } else { e.at };
        fetch.path == e.rel
            && fetch.reps.iter().any(|r| {
                r.ty == e.ty && (r.objs.is_empty() || (at != NONE && r.objs.contains(&at)))
            })
    }

    /// `entity_fetch_v` in the current deferred block, from a fetch outside it.
    #[cold]
    #[inline(never)]
    pub(super) fn block_fetch(
        &mut self,
        sg: SubgraphId,
        path: u32,
        parent: u32,
        req: bool,
        v: u32,
    ) -> u32 {
        // keyed by the plain path, but placed at the typed one while only one branch is
        // in it, as `entity_fetch_v` does: entities under another branch aren't sent for
        let typed = path;
        let path = self.fetch_path(path);
        let key = BlockKey {
            block: self.defer_walk.cur,
            sg,
            path,
            nth: Nth::new(req, v),
        };
        let part = |p: u32| match p {
            NONE => NONE,
            p => self.plan.fetches[p as usize].defer,
        };
        let f = match self.made.blocks.get(&key) {
            // reached from another part's fetch: that one's objects may never come (skipped,
            // or not there yet), so these get a fetch of their own
            Some(&f) if part(self.plan.fetches[f as usize].parent) != part(parent) => {
                let apart = (key, part(parent));
                match self.made.apart.get(&apart) {
                    Some(&f) => {
                        self.widen(f, typed);
                        self.wait_for_parent(f, parent);
                        f
                    }
                    None => {
                        let f = self.new_fetch(sg, parent, typed, req);
                        self.plan.fetches[f as usize].defer = self.defer_walk.cur;
                        self.made.apart.insert(apart, f);
                        f
                    }
                }
            }
            Some(&f) => {
                self.widen(f, typed);
                self.wait_for_parent(f, parent);
                f
            }
            None => {
                let f = self.new_fetch(sg, parent, typed, req);
                self.plan.fetches[f as usize].defer = self.defer_walk.cur;
                self.made.blocks.insert(key, f);
                f
            }
        };
        if self.plan.paths.plain[typed as usize] != typed {
            self.replays.narrowed.push(f);
        }
        f
    }

    /// A deferred fetch reached again from another parent (objects of another type that came
    /// from a fetch of their own): it waits for that one too, or it goes without its objects
    fn wait_for_parent(&mut self, f: u32, parent: u32) {
        if parent != NONE && parent != self.plan.fetches[f as usize].parent {
            self.add_deps(f, vec![parent]);
        }
    }
}

/// The `@defer` walk
pub(super) struct DeferWalk {
    /// The `... @defer(if: $v)` being walked as its "off" copy, in the first part (`defer_if`)
    pub(super) off: u32,
    /// (inline fragment, enclosing block) -> block
    ids: FxMap<(u32, u32), u32>,
    /// block the entity fetches made right now go to (see `defer_fetch`)
    pub(super) cur: u32,
    /// The first root fetch of a root-level `... @defer` block, per subgraph
    roots: FxMap<(SubgraphId, u32), u32>,
    pub(super) later: Vec<DeferredRoot>,
    /// the block `defer_in_primary` is planning into another part's fetch, `NONE` else
    pub(super) reader: u32,
    /// fragment -> the first fragment written like it (`Planner::defer_class`)
    classes: FxMap<u32, u32>,
    /// `defer_in_primary` planned into another selection's field, so a piece may lead back to
    /// the place it's put at (`Planner::without_loop`)
    pub(super) wrote_in_piece: bool,
    /// (path, type) of the objects of each deferred copy being walked inside a field another part
    /// has: paths from in there don't say it's for that type only
    pub(super) within: Vec<(u32, TypeId)>,
    /// (node, piece) -> the copy of the piece that goes there instead (`Planner::without_loop`)
    copies: FxMap<(u32, u32), (u32, (u32, u32))>,
    /// (subgraph, type, selection set) -> `Planner::reach`'s answer. It reads only the schema
    /// and the operation, so an answer holds for the whole planning
    reached: std::cell::RefCell<FxMap<(SubgraphId, TypeId, u32), bool>>,
}

impl DeferWalk {
    /// `ids`' key for fragment `frag` in block `parent`. Identical selections are one set, so
    /// `a { ... @defer { x } }` and `b { ... @defer { x } }` share the fragment: in two deferred
    /// parts each gets a block of its own, as a block has one parent and the executor sends a
    /// block's data only below it. A block under the primary part serves every copy (anything
    /// is below the primary), so the fragment keeps that one
    fn key(&self, frag: u32, parent: u32) -> (u32, u32) {
        if self.ids.contains_key(&(frag, NONE)) {
            (frag, NONE)
        } else {
            (frag, parent)
        }
    }
}

impl Default for DeferWalk {
    fn default() -> Self {
        DeferWalk {
            off: NONE,
            ids: FxMap::default(),
            cur: NONE,
            roots: FxMap::default(),
            later: Vec::new(),
            reader: NONE,
            classes: FxMap::default(),
            wrote_in_piece: false,
            within: Vec::new(),
            copies: FxMap::default(),
            reached: Default::default(),
        }
    }
}

/// Two fragments written the same way, compared as the planner compares selections: same
/// tokens (labels aside, see `same_dirs`), and the same fragment for spreads
pub(crate) fn written_alike(op: &Op, x: FragRef, y: FragRef) -> bool {
    match (x, y) {
        (FragRef::Spread(x), FragRef::Spread(y)) => {
            let (a, b) = (&op.spreads[x as usize], &op.spreads[y as usize]);
            a.frag == b.frag && same_dirs(op.text(a.dirs), op.text(b.dirs))
        }
        (FragRef::Inline(x), FragRef::Inline(y)) => {
            let (a, b) = (&op.inlines[x as usize], &op.inlines[y as usize]);
            op.set_sig[a.set as usize] == op.set_sig[b.set as usize]
                && same_dirs(op.text(a.dirs), op.text(b.dirs))
                && a.cond.map(|c| op.text(c)) == b.cond.map(|c| op.text(c))
        }
        _ => false,
    }
}

/// Same directives on two fragments, as far as fetching goes: a label only names the
/// fragment in the response, so `@defer(label: "x")` and `@defer(label: "y")` fetch the same
fn same_dirs(a: &str, b: &str) -> bool {
    if same_tokens(a, b) {
        return true;
    }
    text::bare_defer(a)
        && text::bare_defer(b)
        && text::defer_dir(a).map(|d| d.1) == text::defer_dir(b).map(|d| d.1)
}
