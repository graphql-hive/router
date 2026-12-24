//! Root fields: which subgraph answers each one, and splitting a root field's selection between owners.

use super::*;

// Lower scores win. Penalties accumulate across the tree: for example,
// 1,000 deep escapes cost as much as an owner that resolves no child fields.
const ROOT_ISSUE: usize = 1_000_000_000;
const ROOT_KEYLESS: usize = 1_000_000;
const ROOT_SUBGRAPH: usize = 10_000;
const ROOT_IDLE: usize = 1_000;

impl<'s, 'o> Planner<'s, 'o> {
    pub(super) fn plan_root(&mut self) {
        let op = self.op;
        let root_ty = self.plan.root_ty();
        let mut last_root = NONE;
        if op.mutation {
            self.root_seq = RootSeq::new(op);
        } else {
            self.root_needs(op.root, root_ty);
        }
        self.root_set(op.root, root_ty, &mut Vec::new(), NONE, &mut last_root);
        if !self.held.is_empty() {
            self.replay_held(0);
        }
        // root-level `... @defer` once the primary root fetches are known, to reuse them
        let mut i = 0;
        while i < self.defer_walk.later.len() {
            let DeferredRoot {
                id,
                set,
                mut wraps,
                conds,
                parent,
            } = self.defer_walk.later[i].clone();
            self.defer_walk.cur = parent;
            if id != NONE {
                self.defer_walk.cur = self.root_block(id);
            }
            self.root_set(set, root_ty, &mut wraps, conds, &mut last_root);
            if !self.held.is_empty() {
                self.replay_held(0);
            }
            self.defer_walk.cur = NONE;
            i += 1;
        }
        // owners of multi-owner fields once every root field made its
        // fetches: one that gets a request anyway is free
        self.pick_owners();
    }

    /// `root_need`: the subgraphs of root fields with one owner, through fragments
    fn root_needs(&mut self, set: u32, root_ty: TypeId) {
        let (s, op) = (self.s, self.op);
        for &sel in op.set(set) {
            let inner = match sel {
                Sel::Field(fid) => {
                    let fd = s.field(root_ty, op.fields[fid as usize].name);
                    if let Some(&[g]) = fd.map(|fd| s.owners(fd)) {
                        if !self.root_need.contains(&g) {
                            self.root_need.push(g);
                        }
                    }
                    continue;
                }
                Sel::Inline(i) => op.inlines[i as usize].set,
                Sel::Spread(sid) => op.frags[op.spreads[sid as usize].frag as usize].set,
            };
            self.root_needs(inner, root_ty);
        }
    }

    /// Root selections; fragments at the root just wrap the fields below
    /// them in their directives, in whichever fetch each field lands.
    fn root_set(
        &mut self,
        set: u32,
        root_ty: TypeId,
        wraps: &mut Vec<Guard>,
        conds: u32,
        last_root: &mut u32,
    ) {
        let (s, op) = (self.s, self.op);
        for &sel in op.set(set) {
            let (cond, dirs, inner) = match sel {
                Sel::Field(fid) => {
                    // out of time: the plan is thrown away, the rest isn't worth planning (only
                    // with fetches, like `build`: one without had nothing to plan)
                    let timed = self.deadline.is_some() && !self.plan.fetches.is_empty();
                    if self.late || timed && self.past_deadline() {
                        return;
                    }
                    self.root_field(fid, root_ty, wraps, conds, last_root);
                    // fields below it with several owners get their fetches now: the next
                    // field only joins its request when nothing comes after it
                    if op.mutation {
                        self.pick_owners();
                    }
                    continue;
                }
                Sel::Inline(i) => {
                    let inl = &op.inlines[i as usize];
                    (inl.cond, inl.dirs, inl.set)
                }
                Sel::Spread(sid) => {
                    let sp = &op.spreads[sid as usize];
                    let fr = &op.frags[sp.frag as usize];
                    (Some(fr.cond), sp.dirs, fr.set)
                }
            };
            // `on Query`, or on an interface / union the root type is in
            let fits = |t: TypeId| t == root_ty || has_type(&s.ty(t).possible, root_ty);
            if cond.is_some_and(|cs| !s.type_by_name(op.text(cs)).is_some_and(fits)) {
                self.record_issue(IssueKind::RootFragment, root_ty, NONE);
                continue;
            }
            if dirs.0 == dirs.1 {
                self.root_set(inner, root_ty, wraps, conds, last_root);
                continue;
            }
            // a query's root-level `... @defer`: its fields get root fetches of their own, under
            // the fragment's other directives
            if !op.mutation && !op.subscription && self.is_defer(dirs) {
                let id = match sel {
                    Sel::Spread(sid) => FragRef::Spread(sid).pack(),
                    Sel::Inline(i) => FragRef::Inline(i).pack(),
                    Sel::Field(_) => unreachable!(),
                };
                let mut wraps = wraps.clone();
                let mut conds = if self.bare_defer(dirs) {
                    conds
                } else {
                    wraps.push(Guard::dirs(dirs));
                    self.push_cond(Guard::dirs(dirs), conds)
                };
                // `@defer(if: $v)`: the deferred copy only when `$v`, and a copy in the part
                // it's written in unless `$v`, walked after the deferred one (so that one
                // doesn't take this copy's fetch for its own): the same requests either way
                let mut off = None;
                let if_var =
                    crate::query_planner::planner::text::defer_dir(op.text(dirs)).and_then(|d| d.1);
                // with a nested `@defer` inside, its fetches would be shared with the deferred
                // copy's and wait on its root fetch: those keep their own root fetches
                if let Some(v) = if_var.filter(|_| !self.defers_inside(inner)) {
                    let (k_off, k_on) = self.defer_off_on(v);
                    let mut off_wraps = wraps.clone();
                    off_wraps.push(Guard::none_of(k_off));
                    off = Some(DeferredRoot {
                        id: NONE,
                        set: inner,
                        wraps: off_wraps,
                        conds: self.push_cond(Guard::none_of(k_off), conds),
                        parent: self.defer_walk.cur,
                    });
                    conds = self.push_cond(Guard::none_of(k_on), conds);
                    wraps.push(Guard::none_of(k_on));
                }
                self.defer_walk.later.push(DeferredRoot {
                    id,
                    set: inner,
                    wraps,
                    conds,
                    parent: self.defer_walk.cur,
                });
                self.defer_walk.later.extend(off);
                continue;
            }
            let conds = self.push_cond(Guard::dirs(dirs), conds);
            wraps.push(Guard::dirs(dirs));
            self.root_set(inner, root_ty, wraps, conds, last_root);
            wraps.pop();
        }
    }

    fn root_field(
        &mut self,
        fid: u32,
        root_ty: TypeId,
        wraps: &[Guard],
        conds: u32,
        last_root: &mut u32,
    ) {
        let (s, op) = (self.s, self.op);
        let name = op.fields[fid as usize].name;
        if name == s.typename || op.masked(fid) {
            return; // answered by the gateway itself
        }
        let Some(fd) = s.field(root_ty, name) else {
            // introspection: answered by the router next to the subgraphs' data
            let written = op.text(op.fields[fid as usize].name_span);
            if matches!(written, "__schema" | "__type") {
                return;
            }
            self.record_issue(IssueKind::UnknownField, root_ty, name);
            return;
        };
        let owners = s.owners(fd);
        if owners.is_empty() {
            self.record_issue(IssueKind::NoOwner, root_ty, name);
            return;
        }
        // a mutation root key runs once, where it's first included
        let key = op.fields[fid as usize].key;
        let seen = if op.mutation {
            self.mut_keys.iter().position(|field| field.key == key)
        } else {
            None
        };
        // where it's written at the root (fragments without directives opened up). A field in
        // a fragment is one field at each spread, the spread decides which copy this is.
        let at = (op.mutation && wraps.is_empty())
            .then(|| self.root_seq.at(fid))
            .flatten();
        let me = op
            .mutation
            .then(|| self.root_seq.copy_at.get(&(fid, wraps.to_vec())).copied())
            .flatten();
        // right after the previous copy at the root, nothing between: it runs at the same
        // position, so it goes next to that copy's places as is (a subgraph merges the two)
        let next_to = seen.filter(|&i| at.is_some_and(|a| a > 0 && self.mut_keys[i].last == a - 1));
        if let Some(i) = seen {
            // merged into each place it may run already (skipping the ones it was walked
            // into up front, see `walk_later_ones`, and the places of its own run: the copy
            // next to them covers those)...
            let places = self.mut_keys[i].places.clone();
            let run = self.mut_keys[i].run.start;
            for (p, place) in places.into_iter().enumerate() {
                if next_to.is_some() && p >= run {
                    continue;
                }
                let done = me.is_some_and(|k| self.mut_keys[i].prewalked.contains(&(p as u32, k)));
                if done {
                    continue;
                }
                let (node, conds) = self.in_place(place, wraps);
                self.root_walk(place.0, node, root_ty, conds, fid);
            }
        }
        // (before the check below: the copy it sits next to may always run)
        if let Some(i) = next_to {
            let dirs = op.fields[fid as usize].dirs;
            let mine = cond_dirs(op, dirs);
            for p in self.mut_keys[i].run.clone() {
                let (fetch, node, own, conds) = self.mut_keys[i].places[p];
                self.root_walk(fetch, node, root_ty, conds, fid);
                // no directives on either: that very place, the copies after this one were
                // walked into it already
                if mine.is_empty() && cond_dirs(op, own).is_empty() {
                    continue;
                }
                self.mut_keys[i].places.push((fetch, node, dirs, conds));
                let q = self.mut_keys[i].places.len() - 1;
                self.walk_later_ones(i, q, fid, wraps, at, root_ty);
            }
            self.mut_keys[i].push_occurrence(mine, at);
            return;
        }
        // ...and here only when none of those is included
        if seen.is_some_and(|i| self.mut_keys[i].always) {
            return;
        }
        // a root fetch of another part: what can be fetched apart from here is deferred
        let mut defer = NONE;
        let (mut wraps, mut conds) = (wraps, conds);
        let fetch = if op.mutation {
            // a field joins the request before it only when nothing was planned
            // after that request: a field's whole value is done before the next
            // field starts, and a later fetch under the earlier field would run
            // after this one (deferred ones run after every field anyway)
            let last = self.plan.fetches.get(*last_root as usize).and_then(|root| {
                let later = &self.plan.fetches[*last_root as usize + 1..];
                (owners.contains(&root.sg) && later.iter().all(|fetch| fetch.defer != NONE))
                    .then_some(root.sg)
            });
            let pref =
                last.unwrap_or_else(|| self.next_root_pick(fid, owners).unwrap_or(owners[0]));
            let g = self.root_owner(fid, fd, pref);
            if last != Some(g) {
                *last_root = self.new_fetch(g, NONE, 0, false);
            }
            *last_root
        } else if self.defer_walk.cur != NONE {
            if self.primary_has(fid, s.fields[fd as usize].ret, wraps) {
                return;
            }
            let (f, found) = self.defer_root(fid, fd, wraps);
            if let Some((n, depth)) = found {
                defer = self.plan.defers[self.defer_walk.cur as usize].inline;
                // that fetch has all of it, under the first `depth` conditions only: none of the
                // rest (a `@defer(if:)`'s too), it reads that very field
                if self.field_covers(
                    n,
                    s.fields[fd as usize].ret,
                    self.plan.fetches[f as usize].sg,
                    fid,
                ) {
                    for &d in wraps[depth..].iter().rev() {
                        debug_assert_eq!(self.plan.conds[conds as usize].0, d);
                        conds = self.plan.conds[conds as usize].1;
                    }
                    wraps = &wraps[..depth];
                }
            }
            f
        } else {
            // an owner with a request already, or one that gets one anyway
            let pref = owners
                .iter()
                .copied()
                .find(|g| self.root_memo.contains_key(g))
                .or_else(|| owners.iter().copied().find(|g| self.root_need.contains(g)))
                .unwrap_or(owners[0]);
            let g = self.root_owner(fid, fd, pref);
            match self.root_memo.get(&g) {
                Some(&f) => f,
                None => {
                    let f = self.new_fetch(g, NONE, 0, false);
                    self.root_memo.insert(g, f);
                    f
                }
            }
        };
        let mut node = self.plan.fetches[fetch as usize].root;
        for guard in wraps {
            node = self.root_guard(node, guard.wrapper());
        }
        if !op.mutation {
            // another block's root fetch: what's below it in that block's fetches is read by
            // this block too, it waits for those
            let (cur, reader) = (self.defer_walk.cur, self.defer_walk.reader);
            let part = self.plan.fetches[fetch as usize].defer;
            if cur != NONE && part != NONE && part != cur {
                self.defer_walk.reader = cur;
            }
            self.root_walk_in(fetch, node, root_ty, conds, fid, defer);
            self.defer_walk.reader = reader;
            return;
        }
        let dirs = op.fields[fid as usize].dirs;
        let mine: Vec<Span> = wraps
            .iter()
            .filter_map(|guard| match guard.kind() {
                GuardKind::Dirs(dirs) => Some(dirs),
                // made for `@defer` only, which a mutation's root doesn't have
                GuardKind::NoneOf(_) => None,
            })
            .chain([dirs])
            .flat_map(|dirs| cond_dirs(op, dirs))
            .collect();
        let Some(i) = seen else {
            let mut key = MutationKey {
                key: op.fields[fid as usize].key,
                occurrences: Vec::new(),
                always: false,
                places: vec![(fetch, node, dirs, conds)],
                prewalked: FxSet::default(),
                run: 0..1,
                last: NONE,
            };
            key.push_occurrence(mine, at);
            self.mut_keys.push(key);
            self.root_walk(fetch, node, root_ty, conds, fid);
            let i = self.mut_keys.len() - 1;
            return self.walk_later_ones(i, 0, fid, wraps, at, root_ty);
        };
        // not (a and b) as exclusive branches: !a, a !b; for every earlier occurrence. Two
        // directives or more would double the copies per occurrence, so those are one
        // condition the router works out per request (`SelectionKind::NoneOf`)
        // each with the conditions it's under, for the fetches below it: they run only when
        // the copy there does (the field's data may come from another place)
        let mut leaves = vec![(node, conds)];
        for o in self.mut_keys[i].occurrences.clone() {
            if o.len() >= 2 {
                let mut atoms = Vec::new();
                // a literal `if:` that never holds: the earlier one is never on
                if !o.iter().all(|&d| cond::push_dirs(op, d, false, &mut atoms)) {
                    continue;
                }
                // every directive a literal that holds: the earlier one is always on
                if atoms.is_empty() {
                    leaves.clear();
                    break;
                }
                let k = self.none_of(atoms, false);
                for (l, c) in leaves.iter_mut() {
                    *l = self.root_guard(*l, SelectionKind::NoneOf(k));
                    *c = self.push_cond(Guard::none_of(k), *c);
                }
                continue;
            }
            let mut next = Vec::new();
            for &(l, lc) in &leaves {
                for j in 0..o.len() {
                    let (mut n, mut c) = (l, lc);
                    for &d in &o[..j] {
                        n = self.root_guard(n, SelectionKind::Cond(d));
                        c = self.push_cond(Guard::dirs(d), c);
                    }
                    let n = self.root_guard(n, SelectionKind::Not(o[j]));
                    next.push((n, self.not_cond(o[j], c)));
                }
            }
            leaves = next;
        }
        let start = self.mut_keys[i].places.len();
        self.mut_keys[i].run = start..start + leaves.len();
        for (n, c) in leaves {
            self.root_walk(fetch, n, root_ty, c, fid);
            self.mut_keys[i].places.push((fetch, n, dirs, c));
            let p = self.mut_keys[i].places.len() - 1;
            self.walk_later_ones(i, p, fid, wraps, at, root_ty);
        }
        self.mut_keys[i].push_occurrence(mine, at);
    }

    /// A mutation field the document repeats is one field at each place it may run first
    /// (place `p` of key `i`, made for `fid` under `wraps`): the later ones' selections go
    /// there now, before the next root field can join its request. Planned when reached, the
    /// next field could already sit in the request, or go next to the fetches below. Later
    /// ones inside a fragment go there under its directives (only `@include`/`@skip` decide
    /// when it runs). `at`: where it's written at the root, if it is.
    fn walk_later_ones(
        &mut self,
        i: usize,
        p: usize,
        fid: u32,
        wraps: &[Guard],
        at: Option<u32>,
        root_ty: TypeId,
    ) {
        let op = self.op;
        let seq = &self.root_seq;
        let Some(copies) = seq.copies.get(&op.fields[fid as usize].key) else {
            return;
        };
        // the ones written after this one (all of them when it isn't listed)
        let start = seq
            .copy_at
            .get(&(fid, wraps.to_vec()))
            .map_or(0, |&k| k as usize + 1);
        // the copies right after it at the root go next to it when they're reached: they're
        // the first ones listed after it
        let run = at.map_or(0..0, |a| a + 1..seq.run_end[a as usize]);
        let later: Vec<(u32, u32, Vec<Guard>)> = copies
            .iter()
            .enumerate()
            .skip(start)
            .skip_while(|(_, (_, w, pos))| w.is_empty() && run.contains(pos))
            .filter(|(_, (f, ..))| !op.masked(*f))
            .map(|(k, (f, w, _))| (k as u32, *f, w.clone()))
            .collect();
        let place = self.mut_keys[i].places[p];
        for (k, f, w) in later {
            let (node, conds) = self.in_place(place, &w);
            self.root_walk(place.0, node, root_ty, conds, f);
            self.mut_keys[i].prewalked.insert((p as u32, k));
        }
    }

    // At every level of a mutation root, only neighbours can share a guard.
    // Going back to an earlier one would move this field ahead of its siblings.
    fn root_guard(&mut self, parent: u32, kind: SelectionKind) -> u32 {
        if !self.op.mutation {
            return self.get_or_append_child(parent, kind);
        }
        let last = self.plan.nodes[parent as usize].last_child;
        if last != NONE && self.plan.nodes[last as usize].kind == kind {
            return last;
        }
        self.append_node(parent, kind)
    }

    /// Where a copy under fragments `wraps` goes in `place`, and the conditions it's under
    fn in_place(&mut self, (_, node, dirs, conds): Place, wraps: &[Guard]) -> (u32, u32) {
        let (mut node, mut conds) = (node, conds);
        let own = cond_dirs(self.op, dirs).into_iter().map(Guard::dirs);
        for guard in own.chain(wraps.iter().copied()) {
            node = self.root_guard(node, guard.wrapper());
            conds = self.push_cond(guard, conds);
        }
        (node, conds)
    }

    /// `conds` and not `d` (a `nones` entry of its atoms)
    fn not_cond(&mut self, d: Span, conds: u32) -> u32 {
        let mut atoms = Vec::new();
        // a literal: always on (`if: false`), or never, and then nothing below runs anyway
        if !cond::push_dirs(self.op, d, false, &mut atoms) || atoms.is_empty() {
            return conds;
        }
        let k = self.none_of(atoms, false);
        self.push_cond(Guard::none_of(k), conds)
    }

    /// The `nones` entry for `atoms`, shared by equal ones made the same way (`defer`: by
    /// `@defer(if:)`, see `defer_nones`)
    pub(super) fn none_of(&mut self, mut atoms: Vec<cond::Atom<'o>>, defer: bool) -> u32 {
        atoms.sort_unstable();
        atoms.dedup();
        let same = |(a, &d): (&Vec<cond::Atom<'o>>, &bool)| *a == atoms && d == defer;
        if let Some(k) = self
            .plan
            .nones
            .iter()
            .zip(&self.plan.defer_nones)
            .position(same)
        {
            return k as u32;
        }
        self.plan.nones.push(atoms);
        self.plan.defer_nones.push(defer);
        (self.plan.nones.len() - 1) as u32
    }

    fn root_walk(&mut self, fetch: u32, node: u32, root_ty: TypeId, conds: u32, fid: u32) {
        self.root_walk_in(fetch, node, root_ty, conds, fid, NONE)
    }

    /// `root_walk`, in `... @defer` fragment `defer`
    fn root_walk_in(
        &mut self,
        fetch: u32,
        node: u32,
        root_ty: TypeId,
        conds: u32,
        fid: u32,
        defer: u32,
    ) {
        let sg = self.plan.fetches[fetch as usize].sg;
        let c = SelectionContext {
            conds,
            defer,
            ..SelectionContext::new(sg, fetch, node, root_ty, 0)
        };
        let mark = self.pending_keys.len();
        if defer == NONE || !self.defer_below(c, fid, false) {
            self.walk_field(c, fid);
        }
        self.finish_pending(mark);
    }

    /// The owner a root field is fetched from: `pref` (already fetched from,
    /// or first), unless what's below it would miss keys there and another
    /// owner does better.
    #[cold]
    #[inline(never)]
    pub(super) fn root_owner(&mut self, fid: u32, fd: u32, pref: SubgraphId) -> SubgraphId {
        let owners = self.s.owners(fd);
        if owners.len() == 1 || self.op.fields[fid as usize].set == NONE {
            return pref;
        }
        let mut best = (self.root_cost(fid, fd, pref), pref);
        for &g in owners {
            if g == pref {
                continue;
            }
            let cost = self.root_cost(fid, fd, g);
            if cost < best.0 {
                best = (cost, g);
            }
        }
        best.1
    }

    /// Fields below root field `fid` planned in `g` that can't be keyed
    /// from there (and spots, worth a lot more).
    fn root_cost(&mut self, fid: u32, fd: u32, g: SubgraphId) -> usize {
        let s = self.s;
        let root_ty = self.plan.root_ty();
        let c = SelectionContext::new(g, NONE, NONE, root_ty, 0);
        let prov = self.child_prov(c, fd);
        let scope = self.child_scope(c, fd);
        let before = self.plan.spots.len();
        let (root, range) = self.set_piece(
            self.op.fields[fid as usize].set,
            g,
            s.fields[fd as usize].ret,
            prov,
            scope,
        );
        let idle = !self.has_local(root);
        let mut used = SgSet::new(s.sg_names.len());
        used.insert(g);
        self.tree_sgs(range, g, &mut used);
        // a piece planned before comes back from its memo without its issues again: use the
        // count from the first time
        let found = self.plan.spots.len() - before;
        let issues = if found > 0 {
            self.root_issues.insert(root, found);
            found
        } else {
            self.root_issues.get(&root).copied().unwrap_or(0)
        };
        let n = issues * ROOT_ISSUE
            + self.keyless_cost(range) * ROOT_KEYLESS
            + used.len * ROOT_SUBGRAPH
            + idle as usize * ROOT_IDLE
            + self.deep_escapes(range);
        let new: Vec<PlanningIssue> = self.plan.spots.drain(before..).collect();
        if !new.is_empty() {
            self.stashed.entry(root).or_default().extend(new);
        }
        n
    }

    /// Does the planned selection resolve anything itself (not just
    /// `__typename`, which any subgraph answers)?
    fn has_local(&self, node: u32) -> bool {
        let mut c = self.plan.nodes[node as usize].first_child;
        while c != NONE {
            let n = &self.plan.nodes[c as usize];
            match n.kind {
                SelectionKind::Field(fid)
                    if self.op.fields[fid as usize].name == self.s.typename => {}
                SelectionKind::Added(_) => {}
                _ => return true,
            }
            c = n.next_sibling;
        }
        false
    }

    /// Subgraphs the escapes in a list (and what they escape in turn) go
    /// to, added to `used`: of several owners, one already in it.
    fn tree_sgs(&mut self, (a, b): (u32, u32), from: SubgraphId, used: &mut SgSet) {
        if self.step_out_of_time() {
            return;
        }
        for i in a..b {
            let e = self.escapes[i as usize];
            if e.is_list() {
                self.tree_sgs(e.range, from, used);
                continue;
            }
            if e.hop {
                // the key's fields come from other subgraphs first: requests too
                let sel = &self.s.ty(e.ty).keys[e.key as usize].sel;
                let o = if e.at != NONE { e.at } else { e.ty };
                for (n, sub) in &sel.fields {
                    if let Ok(Some((h, _))) = self.provider_in(o, *n, sub, from, &mut Vec::new()) {
                        used.insert(h);
                    }
                }
            }
            let g = if e.multi && e.field.written().is_some() {
                let owners = self
                    .s
                    .field(e.ty, self.op.fields[e.field.field_id() as usize].name)
                    .map_or(&[][..], |fd| self.s.owners(fd));
                owners
                    .iter()
                    .copied()
                    .find(|&g| used.contains(g))
                    .unwrap_or(e.sg)
            } else {
                e.sg
            };
            if g == NOBODY {
                continue;
            }
            used.insert(g);
            if e.field.written().is_some()
                && !e.keyless()
                && self.op.fields[e.field.field_id() as usize].set != NONE
            {
                let (r, _) = self.quiet_unit(e.field, g, e.ty);
                self.tree_sgs(r, g, used);
            }
        }
    }

    /// Escaped fields in a list, and in turn what each of them escapes.
    fn deep_escapes(&mut self, (a, b): (u32, u32)) -> usize {
        if self.step_out_of_time() {
            return 0;
        }
        let mut n = 0;
        for i in a..b {
            let e = self.escapes[i as usize];
            if e.is_list() {
                n += self.deep_escapes(e.range);
                continue;
            }
            n += 1;
            if e.field.written().is_some()
                && !e.keyless()
                && !e.multi
                && self.op.fields[e.field.field_id() as usize].set != NONE
            {
                let (r, _) = self.quiet_unit(e.field, e.sg, e.ty);
                n += self.deep_escapes(r);
            }
        }
        n
    }

    /// About how many fetches the escapes of a list make: per relative path,
    /// the fewest subgraphs that cover what escapes there (greedy).
    fn escape_fetches(&mut self, range: (u32, u32), g: SubgraphId) -> usize {
        let mut at: Vec<(u32, Vec<SubgraphId>)> = Vec::new();
        let mut providers = 0;
        self.escape_owners(range, g, &mut at, &mut providers);
        at.sort_unstable_by_key(|x| x.0);
        let mut n = 0;
        let mut i = 0;
        while i < at.len() {
            let j = i + at[i..].iter().take_while(|x| x.0 == at[i].0).count();
            let mut left: Vec<&Vec<SubgraphId>> = at[i..j].iter().map(|x| &x.1).collect();
            while !left.is_empty() {
                // the owner most of what's left can go to
                let mut best = (0, NOBODY);
                for os in &left {
                    for &g in os.iter() {
                        let k = left.iter().filter(|o| o.contains(&g)).count();
                        if k > best.0 || k == best.0 && g < best.1 {
                            best = (k, g);
                        }
                    }
                }
                left.retain(|o| !o.contains(&best.1));
                n += 1;
            }
            i = j;
        }
        n + providers
    }

    /// Owners per escape, and how many required fields need something `g`
    /// can't resolve fetched first (a provider fetch each).
    fn escape_owners(
        &mut self,
        (a, b): (u32, u32),
        g: SubgraphId,
        out: &mut Vec<(u32, Vec<SubgraphId>)>,
        providers: &mut usize,
    ) {
        if self.step_out_of_time() {
            return;
        }
        let s = self.s;
        for i in a..b {
            let e = self.escapes[i as usize];
            if e.is_list() {
                self.escape_owners(e.range, g, out, providers);
                continue;
            }
            if e.req && e.field.written().is_some() {
                let fd = s.field(e.ty, self.op.fields[e.field.field_id() as usize].name);
                let mine = fd
                    .and_then(|fd| s.requires.get(&(fd, e.sg)))
                    .is_some_and(|r| {
                        r.fields
                            .iter()
                            .all(|(n, _)| s.field(e.ty, *n).is_some_and(|f| s.owns(f, g)))
                    });
                if !mine {
                    *providers += 1;
                }
            }
            let multi = e.multi && e.field.written().is_some();
            let owners = match multi
                .then(|| s.field(e.ty, self.op.fields[e.field.field_id() as usize].name))
                .flatten()
            {
                Some(fd) => s.owners(fd).to_vec(),
                None => vec![e.sg],
            };
            out.push((e.rel, owners));
        }
    }

    /// Keyless escapes at the root of a list, those nobody can fetch worth more.
    fn keyless_cost(&mut self, range: (u32, u32)) -> usize {
        if self.keyless == 0 {
            return 0;
        }
        let mut found = Vec::new();
        self.keyless_in(range, &mut found);
        found
            .iter()
            .map(|&k| {
                if self.escapes[k as usize].sg == NOBODY {
                    1000
                } else {
                    1
                }
            })
            .sum()
    }

    /// Escaped fields with several owners, once everything else under the root
    /// field is planned. Pick the owner already fetched at that position, then
    /// one already fetched in that wave (no new request), then the first.
    #[cold]
    #[inline(never)]
    pub(super) fn pick_owners(&mut self) {
        if self.multi_q.is_empty() {
            return;
        }
        // fields with selections first: where what's below stays local pins
        // their owner, leaves then follow them there
        let op = self.op;
        self.multi_q
            .sort_by_key(|(_, e)| op.fields[e.field.field_id() as usize].set == NONE);
        let mut takes: FxMap<(u32, u32, SubgraphId), u32> = FxMap::default();
        let mut i = 0;
        while i < self.multi_q.len() {
            // each one looks at all the others
            if self.late || i & 63 == 63 && self.past_deadline() {
                break;
            }
            let (c, e) = self.multi_q[i];
            i += 1;
            let fd = self
                .s
                .field(e.ty, self.op.fields[e.field.field_id() as usize].name)
                .unwrap();
            self.count_takes(i - 1, &mut takes);
            let Some((g, key)) =
                self.cheapest_owner(c, e.ty, e.rel, fd, e.field.field_id(), &takes)
            else {
                self.record_issue(
                    IssueKind::NoUsableKey,
                    e.ty,
                    self.op.fields[e.field.field_id() as usize].name,
                );
                continue;
            };
            let mut p = self.parked_keys[e.parked as usize];
            p.key = key;
            p.target = g;
            self.add_keys(p);
            self.escape_at(
                c,
                Escape {
                    sg: g,
                    key,
                    multi: false,
                    ..e
                },
            );
        }
        self.replays.multi_off += self.multi_q.len() as u32;
        self.multi_q.clear();
    }

    /// How many of the fields still queued at item `i`'s position each
    /// owner could take, leaving out those that join a fetch already there:
    /// the owner that takes the most makes one fetch instead of several.
    fn count_takes(&mut self, i: usize, takes: &mut FxMap<(u32, u32, SubgraphId), u32>) {
        takes.clear();
        let (c, e) = self.multi_q[i];
        let path = self.fetch_path(e.rel);
        for j in i..self.multi_q.len() {
            let (cj, ej) = self.multi_q[j];
            if cj.fetch != c.fetch || ej.rel != e.rel {
                continue;
            }
            let fd = self
                .s
                .field(ej.ty, self.op.fields[ej.field.field_id() as usize].name)
                .unwrap();
            let owners = self.s.owners(fd);
            if j != i
                && owners
                    .iter()
                    .any(|&g| self.made.plain(g, path, c.fetch).is_some())
            {
                continue;
            }
            for &g in owners {
                *takes.entry((c.fetch, e.rel, g)).or_default() += 1;
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn cheapest_owner(
        &mut self,
        c: SelectionContext,
        o: TypeId,
        path: u32,
        fd: u32,
        fid: u32,
        takes: &FxMap<(u32, u32, SubgraphId), u32>,
    ) -> Option<(SubgraphId, u32)> {
        let rel = path;
        let mut owners: Vec<(SubgraphId, u32)> = self
            .s
            .owners(fd)
            .iter()
            .filter_map(|&g| self.key_here(c, o, g).map(|k| (g, k)))
            .collect();
        // some fields below can't be keyed from one owner: take the owners
        // that leave the fewest of those (looked at only when the first does)
        if owners.len() > 1 && self.unkeyed(Item::field(fid), owners[0].0, o) > 0 {
            let counts: Vec<usize> = owners
                .iter()
                .map(|&(g, _)| self.unkeyed(Item::field(fid), g, o))
                .collect();
            keep_cheapest(&mut owners, &counts);
        }
        // the owners that leave the least below for other fetches (none: it
        // all stays local)
        if owners.len() > 1 && self.op.fields[fid as usize].set != NONE {
            let left: Vec<usize> = owners
                .iter()
                .map(|&(g, _)| {
                    let (r, spots) = self.quiet_unit(Item::field(fid), g, o);
                    spots * 1000 + self.escape_fetches(r, g)
                })
                .collect();
            keep_cheapest(&mut owners, &left);
        }
        let path = self.fetch_path(path);
        let here = owners
            .iter()
            .find(|(g, _)| self.made.plain(*g, path, c.fetch).is_some());
        let depth = self.depth(c.fetch) + 1;
        let same_wave = || {
            owners.iter().find(|(g, _)| {
                self.plan
                    .fetches
                    .iter()
                    .enumerate()
                    .any(|(f, x)| x.sg == *g && x.is_entity() && self.depth(f as u32) == depth)
            })
        };
        // a request to it later on: moved there to share it (`delay_to_batch`)
        let later = || {
            owners.iter().find(|(g, _)| {
                self.plan
                    .fetches
                    .iter()
                    .enumerate()
                    .any(|(f, x)| x.sg == *g && x.is_entity() && self.depth(f as u32) > depth)
            })
        };
        let most = || {
            owners.iter().max_by_key(|(g, _)| {
                (
                    takes.get(&(c.fetch, rel, *g)).copied().unwrap_or(0),
                    std::cmp::Reverse(*g),
                )
            })
        };
        here.or_else(same_wave)
            .or_else(later)
            .or_else(most)
            .copied()
    }

    /// How badly escaped field `fid` planned in `g` on `o` misses keys: the
    /// fields below it that can't be keyed (spots count a lot more).
    fn unkeyed(&mut self, item: Item, g: SubgraphId, o: TypeId) -> usize {
        let (r, spots) = self.quiet_unit(item, g, o);
        self.keyless_cost(r) + spots * 1000
    }

    /// The unit's escapes, planning it if needed. Spots of a unit that may
    /// never be used wait in `stashed` until it is.
    pub(super) fn quiet_unit(
        &mut self,
        item: Item,
        g: SubgraphId,
        o: TypeId,
    ) -> ((u32, u32), usize) {
        let before = self.plan.spots.len();
        let (root, r) = self.escape_unit(item, g, o);
        let n = self.plan.spots.len() - before;
        if n > 0 {
            let new: Vec<PlanningIssue> = self.plan.spots.drain(before..).collect();
            self.stashed.entry(root).or_default().extend(new);
        }
        (r, n)
    }

    /// Of a mutation field's `owners`, one the next fields at the root go to as cheaply as
    /// anywhere: those then join its request. `None` when nothing after it decides.
    #[cold]
    #[inline(never)]
    fn next_root_pick(&mut self, fid: u32, owners: &[SubgraphId]) -> Option<SubgraphId> {
        if owners.len() < 2 {
            return None;
        }
        let (s, op) = (self.s, self.op);
        let set = op.set(op.root);
        let at = set
            .iter()
            .position(|&x| matches!(x, Sel::Field(f) if f == fid))?;
        let root_ty = self.plan.root_ty();
        let mut cand = owners.to_vec();
        for &sel in &set[at + 1..] {
            let Sel::Field(next) = sel else { break };
            let Some(fd) = s.field(root_ty, op.fields[next as usize].name) else {
                break;
            };
            let theirs = s.owners(fd);
            if !cand.iter().any(|g| theirs.contains(g)) {
                break;
            }
            if op.fields[next as usize].set == NONE {
                cand.retain(|g| theirs.contains(g));
                continue;
            }
            // the cheapest of all its owners, when one we share is that cheap
            let mut best = usize::MAX;
            let mut pick = None;
            for &g in theirs {
                let cost = self.root_cost(next, fd, g);
                if cost < best {
                    best = cost;
                    pick = None;
                }
                if cost == best && pick.is_none() && cand.contains(&g) {
                    pick = Some(g);
                }
            }
            return pick.or(Some(cand[0]));
        }
        (cand.len() < owners.len()).then(|| cand[0])
    }
}

/// A mutation root response key: it runs once, where it's first included
pub(super) struct MutationKey {
    key: u32,
    /// the `@include`/`@skip` of each occurrence
    occurrences: Vec<Vec<Span>>,
    /// an occurrence without any: the key always runs by then
    always: bool,
    /// where it may run
    places: Vec<Place>,
    /// later occurrences already walked into a place: (place, its spot in `RootSeq::copies`)
    prewalked: FxSet<(u32, u32)>,
    /// the places of the last occurrence that isn't right after another one: the copies
    /// right after it go next to these
    run: std::ops::Range<usize>,
    /// where the last occurrence walked is written at the root, NONE inside a fragment with
    /// directives
    last: u32,
}

impl MutationKey {
    fn push_occurrence(&mut self, mine: Vec<Span>, at: Option<u32>) {
        self.always |= mine.is_empty();
        self.occurrences.push(mine);
        self.last = at.unwrap_or(NONE);
    }
}

/// A mutation's root, worked out once per plan
#[derive(Default)]
pub(super) struct RootSeq {
    /// the root selections in order, with fragments that have no directives opened up
    /// (`root_set` plans their fields as if written at the root): a field, or NONE for a
    /// fragment with directives
    fields: Vec<u32>,
    /// per position: where the same-key fields from there on end
    run_end: Vec<u32>,
    /// where the next field written at the root is looked for in `fields`
    cursor: usize,
    /// each response key's root fields through fragments, in written order, each (field,
    /// directives of the fragments it's in) once, with its position in `fields` (NONE inside
    /// a fragment with directives). A fragment spread twice under other directives is two
    /// copies of its fields.
    copies: FxMap<u32, Vec<(u32, Vec<Guard>, u32)>>,
    /// a copy's spot in its key's `copies`
    copy_at: FxMap<(u32, Vec<Guard>), u32>,
}

impl RootSeq {
    fn new(op: &Op) -> Self {
        let mut seq = RootSeq::default();
        seq.collect(op, op.root, &mut Vec::new());
        let n = seq.fields.len();
        seq.run_end = vec![0; n];
        let key = |f: u32| (f != NONE).then(|| op.fields[f as usize].key);
        for j in (0..n).rev() {
            let same = j + 1 < n
                && key(seq.fields[j]).is_some()
                && key(seq.fields[j]) == key(seq.fields[j + 1]);
            seq.run_end[j] = if same {
                seq.run_end[j + 1]
            } else {
                j as u32 + 1
            };
        }
        seq
    }

    fn collect(&mut self, op: &Op, set: u32, wraps: &mut Vec<Guard>) {
        for &sel in op.set(set) {
            let (dirs, inner) = match sel {
                Sel::Field(f) => {
                    let mut pos = NONE;
                    if wraps.is_empty() {
                        pos = self.fields.len() as u32;
                        self.fields.push(f);
                    }
                    let std::collections::hash_map::Entry::Vacant(e) =
                        self.copy_at.entry((f, wraps.clone()))
                    else {
                        continue;
                    };
                    let list = self.copies.entry(op.fields[f as usize].key).or_default();
                    e.insert(list.len() as u32);
                    list.push((f, wraps.clone(), pos));
                    continue;
                }
                Sel::Inline(i) => (op.inlines[i as usize].dirs, op.inlines[i as usize].set),
                Sel::Spread(sid) => {
                    let sp = &op.spreads[sid as usize];
                    (sp.dirs, op.frags[sp.frag as usize].set)
                }
            };
            if dirs.0 == dirs.1 {
                self.collect(op, inner, wraps);
                continue;
            }
            if wraps.is_empty() {
                self.fields.push(NONE);
            }
            wraps.push(Guard::dirs(dirs));
            self.collect(op, inner, wraps);
            wraps.pop();
        }
    }

    /// The position of `fid`, written at the root, reached next in written order
    fn at(&mut self, fid: u32) -> Option<u32> {
        let j = self.cursor + self.fields[self.cursor..].iter().position(|&f| f == fid)?;
        self.cursor = j + 1;
        Some(j as u32)
    }
}

/// Keeps the items with the lowest cost, `costs[i]` being `items[i]`'s
fn keep_cheapest<T>(items: &mut Vec<T>, costs: &[usize]) {
    let min = costs.iter().min();
    let mut costs = costs.iter();
    items.retain(|_| costs.next() == min);
}

/// (fetch, node, the field's own directives, the conditions the node is under)
type Place = (u32, u32, Span, u32);

impl<'s, 'o> Planner<'s, 'o> {
    /// Is there a `... @defer` anywhere in `set`, through fragments too?
    pub(super) fn defers_inside(&self, set: u32) -> bool {
        let op = self.op;
        op.set(set).iter().any(|&sel| match sel {
            Sel::Field(fid) => {
                let f = &op.fields[fid as usize];
                f.set != NONE && self.defers_inside(f.set)
            }
            Sel::Inline(i) => {
                let inl = &op.inlines[i as usize];
                self.is_defer(inl.dirs) || self.defers_inside(inl.set)
            }
            Sel::Spread(sp) => {
                let sp = &op.spreads[sp as usize];
                self.is_defer(sp.dirs) || self.defers_inside(op.frags[sp.frag as usize].set)
            }
        })
    }
}

/// A root-level `... @defer` fragment, planned after the rest of the root
#[derive(Clone)]
pub(super) struct DeferredRoot {
    /// the block, `NONE` for the not-deferred copy of a `@defer(if: $v)`, planned in `parent`
    /// itself
    id: u32,
    set: u32,
    /// what wraps it
    wraps: Vec<Guard>,
    conds: u32,
    /// the block it's written in
    parent: u32,
}

/// Subgraphs, as bits: `tree_sgs` asks "in there?" for every escape
struct SgSet {
    bits: Vec<u64>,
    /// `NOBODY`'s bit, after the subgraphs'
    nobody: usize,
    len: usize,
}

impl SgSet {
    fn new(subgraphs: usize) -> Self {
        SgSet {
            bits: vec![0; subgraphs / 64 + 1],
            nobody: subgraphs,
            len: 0,
        }
    }

    fn bit(&self, g: SubgraphId) -> usize {
        if g == NOBODY {
            self.nobody
        } else {
            g as usize
        }
    }

    fn contains(&self, g: SubgraphId) -> bool {
        let b = self.bit(g);
        self.bits[b / 64] & 1 << (b % 64) != 0
    }

    fn insert(&mut self, g: SubgraphId) {
        let b = self.bit(g);
        let w = &mut self.bits[b / 64];
        if *w & 1 << (b % 64) == 0 {
            *w |= 1 << (b % 64);
            self.len += 1;
        }
    }
}
