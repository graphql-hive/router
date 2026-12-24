//! Fetches: making, joining, merging and ordering them into waves.

use super::*;

impl<'s, 'o> Planner<'s, 'o> {
    /// An entity fetch merged from branches under different type conditions that want
    /// different fields asks every entity for all of them. Each branch gets a fetch of its
    /// own instead, keyed by its typed path, with only its units (aliases of one request,
    /// no more waves). Done in place, from what the first pass placed: no second walk.
    pub(super) fn split_branches(&mut self) {
        // only needed here
        let Branches {
            units: at,
            unsplit,
            from_unit,
            ..
        } = std::mem::take(&mut self.branches);
        if at.len() < 2 {
            return;
        }
        // bucketed by fetch (counting sort), then only fetches with branches sorted
        let n = self.plan.fetches.len();
        let mut start = vec![0u32; n + 1];
        for x in &at {
            start[x.fetch as usize + 1] += 1;
        }
        for i in 0..n {
            start[i + 1] += start[i];
        }
        let mut fill = start.clone();
        let mut by = at.clone();
        for x in &at {
            let i = &mut fill[x.fetch as usize];
            by[*i as usize] = *x;
            *i += 1;
        }
        drop(at);
        let mut made: Vec<(u32, Vec<u32>)> = Vec::new();
        let mut held: FxMap<(u32, u32), u32> = FxMap::default();
        for ef in 0..n {
            let group = &mut by[start[ef] as usize..start[ef + 1] as usize];
            let Some(first) = group.first().map(|x| x.path) else {
                continue;
            };
            if group.iter().all(|x| x.path == first) {
                continue;
            }
            group.sort_unstable_by_key(|x| (x.path as u64) << 32 | x.key as u64);
            let group = &*group;
            if !bit(&unsplit, ef as u32) && self.splits(ef as u32, group) {
                let m = self.split(ef as u32, group, &mut held);
                made.push((ef as u32, m));
            }
        }
        if made.is_empty() {
            return;
        }
        // what came after a split fetch may read what any of its branches fetched
        let mut of = vec![NONE; self.plan.fetches.len()];
        for (i, (ef, _)) in made.iter().enumerate() {
            of[*ef as usize] = i as u32;
        }
        let mut add: Vec<u32> = Vec::new();
        for x in 0..self.plan.fetches.len() {
            if of[x] != NONE {
                continue;
            }
            add.clear();
            let f = &self.plan.fetches[x];
            for &d in std::iter::once(&f.parent).chain(f.extra_dependencies.iter()) {
                if d == NONE || (d as usize) >= of.len() || of[d as usize] == NONE {
                    continue;
                }
                let m = &made[of[d as usize] as usize].1;
                if !m.contains(&(x as u32)) {
                    add.extend_from_slice(m);
                }
            }
            if !add.is_empty() {
                self.plan.fetches[x]
                    .extra_dependencies
                    .extend_from_slice(&add);
            }
        }
        // a fetch planned from a unit hangs under the branch that holds it (its keys are there)
        for &(f, p, u) in &from_unit {
            if let Some(&b) = held.get(&(p, u)) {
                if self.plan.fetches[f as usize].parent == p {
                    self.plan.fetches[f as usize].parent = b;
                }
            }
        }
    }

    /// Do the branches in `group` (sorted by typed path) want different fields, and is
    /// `ef` nothing but their units?
    fn splits(&self, ef: u32, group: &[UnitAt]) -> bool {
        // sorted by typed path, then response key
        let first = group[0].path;
        if group[group.len() - 1].path == first {
            return false;
        }
        // each branch's keys (deduped) next to the first one's
        let keys_of = |from: usize| {
            let rel = group[from].path;
            let n = group[from..].iter().take_while(|x| x.path == rel).count();
            (n, &group[from..from + n])
        };
        let same = |a: &[UnitAt], b: &[UnitAt]| {
            let mut ka = a.iter().map(|x| x.key);
            let mut kb = b.iter().map(|x| x.key);
            let (mut pa, mut pb) = (NONE, NONE);
            loop {
                let na = ka.find(|&k| k != pa);
                let nb = kb.find(|&k| k != pb);
                if na != nb {
                    return false;
                }
                let Some(k) = na else { return true };
                (pa, pb) = (k, k);
            }
        };
        let (n0, k0) = keys_of(0);
        let mut at = n0;
        let mut differ = false;
        while at < group.len() {
            let (n, k) = keys_of(at);
            if !same(k0, k) {
                differ = true;
                break;
            }
            at += n;
        }
        if !differ {
            return false;
        }
        let f = &self.plan.fetches[ef as usize];
        if f.has_requires
            || f.is_nested_query
            || !f.ctx.is_empty()
            || f.defer != NONE
            || !f.is_entity()
        {
            return false;
        }
        // on / conditions / units only, and every unit one of the group's
        let mut units = Vec::new();
        if !self.only_units(f.root, &mut units) {
            return false;
        }
        units.sort_unstable();
        units.dedup();
        let mut want: Vec<u32> = group.iter().map(|x| x.unit).collect();
        want.sort_unstable();
        want.dedup();
        units == want
    }

    fn only_units(&self, n: u32, units: &mut Vec<u32>) -> bool {
        self.plan
            .children(n)
            .all(|c| match self.plan.nodes[c as usize].kind {
                SelectionKind::Unit(u, _) => {
                    units.push(u);
                    true
                }
                SelectionKind::On(_) | SelectionKind::Cond(_) => self.only_units(c, units),
                _ => false,
            })
    }

    #[cold]
    #[inline(never)]
    fn split(&mut self, ef: u32, group: &[UnitAt], held: &mut FxMap<(u32, u32), u32>) -> Vec<u32> {
        let (sg, parent) = (
            self.plan.fetches[ef as usize].sg,
            self.plan.fetches[ef as usize].parent,
        );
        let mut made = Vec::new();
        let mut j = 0;
        while j < group.len() {
            let rel = group[j].path;
            let end = j + group[j..].iter().take_while(|x| x.path == rel).count();
            let f = if j == 0 {
                let root = self.append_node(NONE, SelectionKind::Root);
                let x = &mut self.plan.fetches[ef as usize];
                x.root = root;
                x.path = rel;
                ef
            } else {
                let f = self.new_fetch(sg, parent, rel, false);
                self.plan.fetches[f as usize].reps = self.plan.fetches[ef as usize].reps.clone();
                self.plan.fetches[f as usize].extra_dependencies =
                    self.plan.fetches[ef as usize].extra_dependencies.clone();
                made.push(f);
                f
            };
            for &UnitAt {
                unit, ty, conds, ..
            } in &group[j..end]
            {
                held.entry((ef, unit)).or_insert(f);
                let root = self.plan.fetches[f as usize].root;
                let mut node = self.get_or_append_child(root, SelectionKind::On(ty));
                for guard in self.cond_list(conds) {
                    node = self.find_cond(node, guard);
                }
                if !self
                    .plan.children(node)
                    .any(|c| matches!(self.plan.nodes[c as usize].kind, SelectionKind::Unit(u, _) if u == unit))
                {
                    self.append_node(node, SelectionKind::Unit(unit, ty));
                }
            }
            j = end;
        }
        made
    }

    /// Second pass: the fetches again, with type conditions kept in the paths
    /// that clashed. Planned pieces, fragments and units don't depend on how
    /// fetches are keyed, so they're all reused; only the fetch walk reruns.
    pub(super) fn again(&mut self) {
        self.plan.stats.second_pass = true;
        self.clash.begin_second_pass();
        // drop the fetches at clashed paths and everything below them
        let n = self.plan.fetches.len();
        let mut dead: Vec<bool> = self
            .plan
            .fetches
            .iter()
            .map(|x| {
                x.is_entity()
                    && self
                        .clash
                        .typed_exact
                        .contains(&self.plan.paths.plain[x.path as usize])
            })
            .collect();
        // and what hangs under them or reads from them (a @requires input from another
        // branch): those are placed again too, so they read from the new fetches
        let mut changed = true;
        while changed {
            changed = false;
            for f in 0..n {
                if dead[f] {
                    continue;
                }
                let x = &self.plan.fetches[f];
                if (x.parent != NONE && dead[x.parent as usize])
                    || x.extra_dependencies.iter().any(|&d| dead[d as usize])
                {
                    dead[f] = true;
                    changed = true;
                }
            }
        }
        self.made.retain(|f| !dead[f as usize]);
        self.unit_keys.clear();
        self.path_units.clear();
        // place again what went into them, now keyed by typed paths
        let mut placed = std::mem::take(&mut self.replays.placed_before);
        placed.push(std::mem::take(&mut self.replays.placed));
        for &(ef, c, e) in placed.iter().flatten() {
            if dead[ef as usize] && !dead[c.fetch as usize] {
                self.escape_at(c, e);
            }
        }
        // and the replays skipped as done, that lead to a clashed path: done
        // for one branch only, which may now be a different fetch
        let skipped = std::mem::take(&mut self.replays.skipped);
        for &(c, e, path, econds) in &skipped {
            if !dead[c.fetch as usize]
                && self
                    .clash
                    .typed
                    .contains(&self.plan.paths.plain[path as usize])
            {
                let fp = self.fpath(path);
                if self.first_replay(&e, fp, &c, econds) {
                    self.replay_one(c, e.range, path, econds, (e.ty, e.outer), e.on);
                }
            }
        }
        self.pick_owners();
        self.drop_fetches(&dead);
    }

    /// Removes the marked fetches, renumbering the rest.
    fn drop_fetches(&mut self, dead: &[bool]) {
        let mut id = vec![NONE; self.plan.fetches.len()];
        let mut next = 0;
        for (f, d) in id.iter_mut().enumerate() {
            if !dead.get(f).copied().unwrap_or(false) {
                *d = next;
                next += 1;
            }
        }
        // fetch ids change: the ones replays noted are stale
        self.replays.gen += 1;
        self.branches.renumber(&id);
        // a block waiting on a dropped fetch waits on nothing: a new one is noted when
        // its list is placed again
        self.plan.defer_reads.retain_mut(|(_, f)| {
            *f = id[*f as usize];
            *f != NONE
        });
        let mut f = 0;
        self.plan.fetches.retain(|_| {
            f += 1;
            !dead.get(f - 1).copied().unwrap_or(false)
        });
        for x in &mut self.plan.fetches {
            if x.parent != NONE {
                x.parent = id[x.parent as usize];
            }
            for d in &mut x.extra_dependencies {
                *d = id[*d as usize];
            }
        }
        self.made = FetchMemos::default();
    }

    pub(super) fn new_fetch(&mut self, sg: SubgraphId, parent: u32, path: u32, req: bool) -> u32 {
        let root = self.append_node(NONE, SelectionKind::Root);
        let defer = if parent == NONE {
            NONE
        } else {
            self.plan.fetches[parent as usize].defer
        };
        // doubling thousands of them leaves megabytes unused
        let fetches = &mut self.plan.fetches;
        if fetches.len() >= 1024 && fetches.len() == fetches.capacity() {
            fetches.reserve_exact(fetches.len() / 4);
        }
        self.plan.fetches.push(Fetch {
            sg,
            root,
            parent,
            path,
            wave: 0,
            reps: Vec::new(),
            extra_dependencies: Vec::new(),
            has_requires: req,
            is_nested_query: false,
            ctx: Vec::new(),
            defer,
        });
        self.plan.fetches.len() as u32 - 1
    }

    /// The path entity fetches (and replays) are keyed by: type conditions
    /// left out, except on the way to a path that needs them.
    pub(super) fn fpath(&mut self, path: u32) -> u32 {
        if self.clash.typed.is_empty() {
            return self.plan.paths.plain[path as usize];
        }
        if let Some(&c) = self.clash.canon.get(path as usize).filter(|&&c| c != NONE) {
            return c;
        }
        let (parent, key, list, on) = self.plan.paths.nodes[path as usize];
        let c = if path == 0 {
            0
        } else {
            let cp = self.fpath(parent);
            let keep = on != NONE
                && self
                    .clash
                    .typed
                    .contains(&self.plan.paths.plain[path as usize]);
            self.plan
                .paths
                .child(cp, key, list, if keep { on } else { NONE })
        };
        if self.clash.canon.len() <= path as usize {
            self.clash.canon.resize(path as usize + 1, NONE);
        }
        self.clash.canon[path as usize] = c;
        c
    }

    /// The path an entity fetch is keyed by: plain, or fully typed at a
    /// path that clashed.
    pub(super) fn fetch_path(&mut self, path: u32) -> u32 {
        let plain = self.plan.paths.plain[path as usize];
        if self.clash.typed_exact.is_empty() {
            return plain;
        }
        if let Some(&c) = self
            .clash
            .fetch_canon
            .get(path as usize)
            .filter(|&&c| c != NONE)
        {
            return c;
        }
        let c = if self.clash.typed_exact.contains(&plain) {
            path
        } else {
            plain
        };
        if self.clash.fetch_canon.len() <= path as usize {
            self.clash.fetch_canon.resize(path as usize + 1, NONE);
        }
        self.clash.fetch_canon[path as usize] = c;
        c
    }

    pub(super) fn entity_fetch(
        &mut self,
        sg: SubgraphId,
        path: u32,
        parent: u32,
        req: bool,
    ) -> u32 {
        self.entity_fetch_v(sg, path, parent, req, 0)
    }

    /// `v`: another fetch for the same place (see `requires_fetch`)
    pub(super) fn entity_fetch_v(
        &mut self,
        sg: SubgraphId,
        path: u32,
        parent: u32,
        req: bool,
        v: u32,
    ) -> u32 {
        if self.defer_walk.cur != NONE
            && self.plan.fetches[parent as usize].defer != self.defer_walk.cur
        {
            return self.block_fetch(sg, path, parent, req, v);
        }
        let typed = path;
        let path = self.fetch_path(path);
        let key = FetchKey {
            sg,
            path,
            parent,
            nth: Nth::new(req, v),
        };
        let narrow = self.plan.paths.plain[typed as usize] != typed;
        if let Some(&f) = self.made.entities.get(&key) {
            self.widen(f, typed);
            if narrow {
                self.replays.narrowed.push(f);
            }
            return f;
        }
        // keyed by the plain path, but while only one branch is in it the type conditions
        // stay: entities under another branch's same field aren't sent for
        let f = self.new_fetch(sg, parent, typed, req);
        self.made.entities.insert(key, f);
        if narrow {
            self.replays.narrowed.push(f);
        }
        f
    }

    /// Entity fetch `f` reached at `typed` too: when that's under another type condition
    /// than its own path, the plain path takes both
    pub(super) fn widen(&mut self, f: u32, typed: u32) {
        if self.plan.fetches[f as usize].path != typed {
            self.plan.fetches[f as usize].path = self.fetch_path(typed);
        }
    }

    /// `widen`, and noted for the list being replayed (see `replayed`)
    pub(super) fn widen_noted(&mut self, f: u32, typed: u32) {
        self.widen(f, typed);
        if self.plan.paths.plain[typed as usize] != typed {
            self.replays.narrowed.push(Replays::NOTED | f);
        }
    }

    /// A root query to `sg` merged in at `path`, below `parent`.
    pub(super) fn query_fetch(&mut self, sg: SubgraphId, path: u32, parent: u32) -> u32 {
        let path = self.fetch_path(path);
        if let Some(&f) = self.made.queries.get(&(sg, path, parent)) {
            return f;
        }
        let f = self.new_fetch(sg, parent, path, false);
        self.plan.fetches[f as usize].is_nested_query = true;
        self.made.queries.insert((sg, path, parent), f);
        f
    }

    /// `at`: the object the representation is for (NONE: any of `ty`'s).
    pub(super) fn add_rep(&mut self, f: u32, ty: TypeId, key: u32, req: u32, at: TypeId) {
        let at = if at == ty { NONE } else { at };
        let reps = &mut self.plan.fetches[f as usize].reps;
        let i = match reps.iter().position(|r| r.ty == ty) {
            Some(i) => {
                // narrowed only while every caller is
                let r = &mut reps[i];
                if at == NONE {
                    r.objs.clear();
                } else if !r.objs.is_empty() && !r.objs.contains(&at) {
                    r.objs.push(at);
                }
                i
            }
            None => {
                reps.push(RepresentationPlan {
                    ty,
                    key,
                    requiring_fields: Vec::new(),
                    objs: if at == NONE { Vec::new() } else { vec![at] },
                });
                reps.len() - 1
            }
        };
        if req != NONE && !reps[i].requiring_fields.contains(&req) {
            reps[i].requiring_fields.push(req);
        }
    }

    /// wave = 1 + latest of parent and deps. Mutation root fields run one
    /// after another: each root fetch starts after everything planned before it.
    pub fn compute_waves(&mut self) {
        loop {
            let mut changed = false;
            let mut running = 0;
            for i in 0..self.plan.fetches.len() {
                let f = &self.plan.fetches[i];
                let w = if f.parent != NONE {
                    let mut w = self.plan.fetches[f.parent as usize].wave;
                    for &d in &f.extra_dependencies {
                        w = w.max(self.plan.fetches[d as usize].wave);
                    }
                    w + 1
                } else if self.op.mutation && i > 0 {
                    running + 1
                } else {
                    0
                };
                running = running.max(w);
                if self.plan.fetches[i].wave != w {
                    self.plan.fetches[i].wave = w;
                    changed = true;
                }
            }
            self.plan.max_wave = running;
            if !changed {
                return;
            }
            // waves only grow past the fetch count when fetches wait on each
            // other in a circle (fields that @require each other)
            if running as usize > self.plan.fetches.len() {
                self.record_issue(IssueKind::RequiresCycle, self.s.query, NONE);
                return;
            }
        }
    }

    /// Wave by parents only (deps come later in compute_waves).
    pub(super) fn depth(&self, mut f: u32) -> u32 {
        let mut d = 0;
        while self.plan.fetches[f as usize].parent != NONE {
            f = self.plan.fetches[f as usize].parent;
            d += 1;
        }
        d
    }

    /// Entity fetches to one subgraph at the same place, in the same wave: one
    /// `_entities` call, not two (mostly a field kept apart for its @requires
    /// and the plain fetch next to it).
    pub(super) fn join_same_place(&mut self) {
        let mut keys: Vec<(SubgraphId, u32, u32, u32, u32, u32)> = self
            .plan
            .fetches
            .iter()
            .enumerate()
            .filter(|(_, x)| x.is_entity() && x.ctx.is_empty())
            .map(|(i, x)| (x.sg, x.path, x.parent, x.defer, x.wave, i as u32))
            .collect();
        if keys.len() < 2 {
            return;
        }
        keys.sort_unstable();
        let mut dead: Vec<bool> = Vec::new();
        let mut a = 0;
        for i in 1..keys.len() {
            let (k, f) = (
                (keys[i].0, keys[i].1, keys[i].2, keys[i].3, keys[i].4),
                keys[i].5,
            );
            let ka = (keys[a].0, keys[a].1, keys[a].2, keys[a].3, keys[a].4);
            if k != ka {
                a = i;
                continue;
            }
            let to = keys[a].5;
            if !self.can_join(to, f) {
                continue;
            }
            self.join(to, f);
            if dead.is_empty() {
                dead = vec![false; self.plan.fetches.len()];
            }
            dead[f as usize] = true;
        }
        if !dead.is_empty() {
            self.drop_fetches(&dead);
        }
    }

    /// Representations that can go as one: same key per type, sent for the same
    /// objects, and @requires fields that don't need one field two ways. One that
    /// waits on other fetches may read fields those got only under @skip/@include:
    /// an entity missing one isn't sent at all, so that's only safe without them.
    fn can_join(&self, a: u32, b: u32) -> bool {
        let (x, y) = (
            &self.plan.fetches[a as usize],
            &self.plan.fetches[b as usize],
        );
        let same_deps = x.extra_dependencies.len() == y.extra_dependencies.len()
            && x.extra_dependencies
                .iter()
                .all(|d| y.extra_dependencies.contains(d));
        if !same_deps && self.op_has_dirs() {
            return false;
        }
        y.reps.iter().all(|rb| {
            let Some(ra) = x.reps.iter().find(|r| r.ty == rb.ty) else {
                return true;
            };
            ra.key == rb.key
                && ra.objs == rb.objs
                && !rb.requiring_fields.iter().any(|&q| {
                    ra.requiring_fields.iter().any(|&p| {
                        p != q
                            && sels_clash(
                                &self.s.requires[&(p, x.sg)],
                                &self.s.requires[&(q, x.sg)],
                            )
                    })
                })
        })
    }

    /// Any directive written in the operation (@skip/@include, mostly).
    fn op_has_dirs(&self) -> bool {
        let op = self.op;
        op.fields.iter().any(|f| f.dirs.0 != f.dirs.1)
            || op.inlines.iter().any(|f| f.dirs.0 != f.dirs.1)
            || op.spreads.iter().any(|f| f.dirs.0 != f.dirs.1)
    }

    /// Fetch `b` into `a`: its representations, waits, selection and
    /// everything that pointed at it.
    fn join(&mut self, a: u32, b: u32) {
        for r in std::mem::take(&mut self.plan.fetches[b as usize].reps) {
            let reps = &mut self.plan.fetches[a as usize].reps;
            match reps.iter_mut().find(|x| x.ty == r.ty) {
                Some(x) => {
                    for q in r.requiring_fields {
                        if !x.requiring_fields.contains(&q) {
                            x.requiring_fields.push(q);
                        }
                    }
                }
                None => reps.push(r),
            }
        }
        let deps = std::mem::take(&mut self.plan.fetches[b as usize].extra_dependencies);
        self.add_deps(a, deps);
        self.plan.fetches[a as usize].has_requires |= self.plan.fetches[b as usize].has_requires;
        let (ra, rb) = (
            self.plan.fetches[a as usize].root,
            self.plan.fetches[b as usize].root,
        );
        self.graft(ra, rb);
        for (_, f) in &mut self.plan.defer_reads {
            if *f == b {
                *f = a;
            }
        }
        for x in &mut self.plan.fetches {
            if x.parent == b {
                x.parent = a;
            }
            if let Some(i) = x.extra_dependencies.iter().position(|&d| d == b) {
                if x.extra_dependencies.contains(&a) {
                    x.extra_dependencies.remove(i);
                } else {
                    x.extra_dependencies[i] = a;
                }
            }
        }
    }

    /// The children of `src` into `dst`, the same selection merged.
    fn graft(&mut self, dst: u32, src: u32) {
        let mut c = self.plan.nodes[src as usize].first_child;
        while c != NONE {
            let next = self.plan.nodes[c as usize].next_sibling;
            let kind = self.plan.nodes[c as usize].kind;
            let found = self
                .plan
                .children(dst)
                .find(|&d| self.plan.nodes[d as usize].kind == kind);
            if let SelectionKind::Unit(u, _) = kind {
                if !self.plan.unit_objs.is_empty() {
                    self.move_unit_objs(dst, src, u, found.is_some());
                }
            }
            match found {
                Some(d) => self.graft(d, c),
                None => {
                    self.plan.nodes[c as usize].next_sibling = NONE;
                    let last = self.plan.nodes[dst as usize].last_child;
                    if last == NONE {
                        self.plan.nodes[dst as usize].first_child = c;
                    } else {
                        self.plan.nodes[last as usize].next_sibling = c;
                    }
                    self.plan.nodes[dst as usize].last_child = c;
                }
            }
            c = next;
        }
    }

    /// Unit `u` moves from under `src` to under `dst` (`in_dst`: it's there already): the
    /// object types it's asked for go along. No entry means all of them.
    fn move_unit_objs(&mut self, dst: u32, src: u32, u: u32, in_dst: bool) {
        let from = self.plan.unit_objs.remove(&(src, u));
        if !in_dst {
            if let Some(o) = from {
                self.plan.unit_objs.insert((dst, u), o);
            }
            return;
        }
        // already asked for on all types under `dst`
        let Some(to) = self.plan.unit_objs.get_mut(&(dst, u)) else {
            return;
        };
        let Some(o) = from.filter(|o| !o.is_empty()) else {
            to.clear(); // asked for on all types under `src`
            return;
        };
        if to.is_empty() {
            return;
        }
        for t in o {
            if !to.contains(&t) {
                to.push(t);
            }
        }
    }

    /// Moves an entity fetch to a later wave when another request to the same
    /// subgraph runs there, so the two merge. Never past the last wave, never
    /// past anything waiting on it, never to the next mutation field.
    pub(super) fn delay_to_batch(&mut self, entity_reuse: bool) {
        // mutation fields run one after another: nothing moves to the next one's root fetch
        let mut roots: Vec<u32> = if self.op.mutation {
            (self.plan.fetches.iter())
                .filter(|x| x.parent == NONE)
                .map(|x| x.wave)
                .collect()
        } else {
            Vec::new()
        };
        roots.sort_unstable();
        let n = self.plan.fetches.len();
        // what waits on each fetch: `waiting[start[f]..start[f + 1]]`
        let mut start = vec![0u32; n + 1];
        for x in &self.plan.fetches {
            for &d in x
                .extra_dependencies
                .iter()
                .chain((x.parent != NONE).then_some(&x.parent))
            {
                start[d as usize + 1] += 1;
            }
        }
        for i in 0..n {
            start[i + 1] += start[i];
        }
        let mut waiting = vec![0u32; start[n] as usize];
        let mut fill = start.clone();
        for (i, x) in self.plan.fetches.iter().enumerate() {
            for &d in x
                .extra_dependencies
                .iter()
                .chain((x.parent != NONE).then_some(&x.parent))
            {
                waiting[fill[d as usize] as usize] = i as u32;
                fill[d as usize] += 1;
            }
        }
        let waiting = FetchDependents {
            start,
            list: waiting,
        };
        let copies = entity_reuse.then(|| self.copies());
        // waves with an entity request per subgraph (and deferred block: requests
        // never merge across blocks), as they were before any move
        let mut waves: Vec<(SubgraphId, u32, u32)> = self
            .plan
            .fetches
            .iter()
            .filter(|x| x.is_entity())
            .map(|x| (x.sg, x.defer, x.wave))
            .collect();
        waves.sort_unstable();
        waves.dedup();
        // latest first: a fetch moved later lets what it waits on move too
        let mut order: Vec<u32> = (0..n as u32)
            .filter(|&f| self.plan.fetches[f as usize].is_entity())
            .collect();
        order.sort_by_key(|&f| (std::cmp::Reverse(self.plan.fetches[f as usize].wave), f));
        for f in order {
            let limit = waiting
                .of(f)
                .iter()
                .map(|&w| self.plan.fetches[w as usize].wave)
                .min()
                .unwrap_or(self.plan.max_wave + 1);
            let x = &self.plan.fetches[f as usize];
            // the root fetch of `f`'s own mutation field, then the next field's
            let mut r = f;
            while self.plan.fetches[r as usize].parent != NONE {
                r = self.plan.fetches[r as usize].parent;
            }
            let own = self.plan.fetches[r as usize].wave;
            let next_root = roots[roots.partition_point(|&w| w <= own)..].first();
            let limit = next_root.map_or(limit, |&w| limit.min(w));
            // the last wave after this one, before anything waits on it, with
            // a request to the same subgraph (they all end up in that one)
            let i = waves.partition_point(|&(g, d, w)| (g, d, w) <= (x.sg, x.defer, x.wave));
            let mut to = waves[i..]
                .iter()
                .take_while(|&&(g, d, w)| g == x.sg && d == x.defer && w < limit)
                .last()
                .map(|&(_, _, w)| w);
            if let Some(c) = copies.as_ref().filter(|c| c.0[f as usize].is_some()) {
                to = self.reuse_target(c, f, &waves[i..], limit);
            }
            let Some(w) = to else { continue };
            self.plan.fetches[f as usize].wave = w;
        }
        // Moving groups across mutation fields could reorder their side effects.
        if roots.len() > 1 {
            return;
        }
        self.merge_groups(&waiting, copies.as_ref());
    }

    /// With entity reuse on: the last wave `f` can move to, in `waves` (those
    /// after it, see `delay_to_batch`), that has a request to its subgraph it
    /// can join. It stops at one with a fetch it could copy from or give to:
    /// run apart, the later one copies what the earlier one got.
    #[cold]
    #[inline(never)]
    fn reuse_target(
        &self,
        c: &ReuseIndex,
        f: u32,
        waves: &[(SubgraphId, u32, u32)],
        limit: u32,
    ) -> Option<u32> {
        let x = &self.plan.fetches[f as usize];
        let mut to = None;
        for &(g, d, w) in waves {
            if g != x.sg || d != x.defer || w >= limit {
                break;
            }
            let mut there = false;
            for &i in &c.1[&(x.sg, x.defer)] {
                if self.plan.fetches[i as usize].wave != w || i == f {
                    continue;
                }
                if c.conflict(f, i) {
                    return to;
                }
                there = true;
            }
            // (a wave the others moved out of is left alone)
            if there {
                to = Some(w);
            }
        }
        to
    }

    /// With entity reuse on: whether `f` moved to wave `to` (waves by `w`)
    /// would share a request with a fetch it conflicts with (`ReuseIndex::conflict`).
    #[cold]
    #[inline(never)]
    fn clash_at(&self, c: &ReuseIndex, f: u32, to: u32, w: &[u32]) -> bool {
        if c.0[f as usize].is_none() {
            return false;
        }
        let x = &self.plan.fetches[f as usize];
        c.1[&(x.sg, x.defer)]
            .iter()
            .any(|&i| i != f && w[i as usize] == to && c.conflict(f, i))
    }

    /// `ReuseIndex` of every fetch.
    #[cold]
    #[inline(never)]
    fn copies(&self) -> ReuseIndex {
        let typename = Leaf::plain(self.s.typename);
        // groups (subgraph, block, type) where one fetch right below a root fetch
        // is ready before another: only their fetches can have a `conflict`
        // ordered by group, then wave
        #[derive(PartialEq, Eq, PartialOrd, Ord)]
        struct ReuseFetch {
            sg: SubgraphId,
            defer: u32,
            ty: TypeId,
            wave: u32,
            top: bool,
            fetch: u32,
        }
        let mut cand: Vec<ReuseFetch> = Vec::new();
        for (i, x) in self.plan.fetches.iter().enumerate() {
            if !x.is_entity() || x.reps.len() != 1 || !x.reps[0].objs.is_empty() {
                continue;
            }
            if !x.ctx.is_empty() {
                continue;
            }
            let top = !self.plan.fetches[x.parent as usize].is_entity();
            cand.push(ReuseFetch {
                sg: x.sg,
                defer: x.defer,
                ty: x.reps[0].ty,
                wave: x.wave,
                top,
                fetch: i as u32,
            });
        }
        cand.sort_unstable();
        let mut keep = vec![false; self.plan.fetches.len()];
        for run in cand.chunk_by(|a, b| (a.sg, a.defer, a.ty) == (b.sg, b.defer, b.ty)) {
            let last = run[run.len() - 1].wave;
            if run.iter().any(|c| c.top && c.wave < last) {
                for c in run {
                    keep[c.fetch as usize] = true;
                }
            }
        }
        let mut all: Vec<Option<ReuseCandidate>> = self
            .plan
            .fetches
            .iter()
            .enumerate()
            .map(|(i, x)| {
                if !keep[i] {
                    return None;
                }
                let mut fields = Vec::new();
                if !self.leaves(self.plan.nodes[x.root as usize].first_child, &mut fields) {
                    return None;
                }
                fields.retain(|&f| f != typename);
                fields.sort_unstable();
                fields.dedup();
                let mask = fields.iter().fold(0, |m, f| m | f.bit());
                Some(ReuseCandidate {
                    wave: x.wave,
                    sg: x.sg,
                    defer: x.defer,
                    ty: x.reps[0].ty,
                    mask,
                    fields,
                    first: u32::MAX,
                    top: !self.plan.fetches[x.parent as usize].is_entity(),
                })
            })
            .collect();
        // the first source of each, among fetches of its subgraph and type right
        // below a root fetch; only fetches with a `conflict` keep theirs, the
        // rest move as without reuse
        let mut idx: Vec<usize> = (0..all.len()).filter(|&i| all[i].is_some()).collect();
        let group = |c: &ReuseCandidate| (c.sg, c.defer, c.ty);
        idx.sort_by_key(|&i| group(all[i].as_ref().unwrap()));
        let mut linked = vec![false; all.len()];
        let mut firsts = vec![u32::MAX; all.len()];
        let mut tops = Vec::new();
        for run in idx
            .chunk_by(|&a, &b| group(all[a].as_ref().unwrap()) == group(all[b].as_ref().unwrap()))
        {
            tops.clear();
            tops.extend(
                run.iter()
                    .copied()
                    .filter(|&i| all[i].as_ref().unwrap().top),
            );
            for &g in run {
                let copier = all[g].as_ref().unwrap();
                let covering = |&&s: &&usize| {
                    let src = all[s].as_ref().unwrap();
                    src.wave < copier.wave && ReuseIndex::covers(src, copier)
                };
                let Some(first) = tops
                    .iter()
                    .filter(covering)
                    .map(|&s| all[s].as_ref().unwrap().wave)
                    .min()
                else {
                    continue;
                };
                linked[g] = true;
                for &s in tops.iter().filter(covering) {
                    if all[s].as_ref().unwrap().wave == first {
                        linked[s] = true;
                    }
                }
                firsts[g] = first;
            }
        }
        for (c, first) in all.iter_mut().zip(firsts) {
            if let Some(c) = c {
                c.first = first;
            }
        }
        let mut peers: FxMap<(SubgraphId, u32), Vec<u32>> = FxMap::default();
        for (c, &l) in all.iter_mut().zip(&linked) {
            if !l {
                *c = None;
            } else if let Some(c) = c {
                peers.entry((c.sg, c.defer)).or_default();
            }
        }
        for (i, x) in self.plan.fetches.iter().enumerate() {
            if !x.is_entity() {
                continue;
            }
            if let Some(v) = peers.get_mut(&(x.sg, x.defer)) {
                v.push(i as u32);
            }
        }
        ReuseIndex(all, peers)
    }

    /// The leaf fields from `n` on, through type conditions and selections
    /// planned once. `false` when there's an object field or a condition.
    fn leaves(&self, mut n: u32, out: &mut Vec<Leaf>) -> bool {
        while n != NONE {
            let node = &self.plan.nodes[n as usize];
            let ok = match node.kind {
                SelectionKind::On(_) => self.leaves(node.first_child, out),
                SelectionKind::Unit(root, _) | SelectionKind::Shared(root, _) => {
                    self.leaves(self.plan.nodes[root as usize].first_child, out)
                }
                SelectionKind::Spread(v, _) => {
                    let root = self.plan.variants[v as usize].root;
                    self.leaves(self.plan.nodes[root as usize].first_child, out)
                }
                _ if node.first_child != NONE => false,
                SelectionKind::Field(fid) => {
                    let f = &self.op.fields[fid as usize];
                    let plain = f.alias.is_none() && f.args.0 == f.args.1 && f.dirs.0 == f.dirs.1;
                    out.push(if plain {
                        Leaf::plain(f.name)
                    } else {
                        Leaf::signature(f.field_signature)
                    });
                    true
                }
                SelectionKind::Added(name) => {
                    out.push(Leaf::plain(name));
                    true
                }
                _ => false,
            };
            if !ok {
                return false;
            }
            n = node.next_sibling;
        }
        true
    }

    /// What `delay_to_batch` can't do one fetch at a time: move every request
    /// to a subgraph in one wave into a later one to it, pushing what waits on
    /// them later too (only where that adds no request, never past the last
    /// wave).
    #[cold]
    #[inline(never)]
    fn merge_groups(&mut self, waiting: &FetchDependents, copies: Option<&ReuseIndex>) {
        let n = self.plan.fetches.len();
        let mut groups: FxMap<(SubgraphId, u32, u32), u32> = FxMap::default();
        for x in self.plan.fetches.iter().filter(|x| x.is_entity()) {
            *groups.entry((x.sg, x.defer, x.wave)).or_default() += 1;
        }
        let mut sgs: Vec<(SubgraphId, u32)> = groups.keys().map(|&(g, d, _)| (g, d)).collect();
        sgs.sort_unstable();
        sgs.dedup();
        if groups.len() == sgs.len() {
            return; // one request per subgraph already
        }
        let mut waves: Vec<u32> = self.plan.fetches.iter().map(|x| x.wave).collect();
        loop {
            let mut keys: Vec<(SubgraphId, u32, u32)> = groups.keys().copied().collect();
            keys.sort_unstable();
            let mut done = false;
            for i in 0..keys.len() {
                let (g, d, from) = keys[i];
                // the later waves with a request to the same subgraph, latest first
                for j in (i + 1..keys.len()).rev() {
                    let (g2, d2, to) = keys[j];
                    if g2 != g || d2 != d {
                        continue;
                    }
                    let mut w = waves.clone();
                    let mut gr = groups.clone();
                    let members: Vec<u32> = (0..n as u32)
                        .filter(|&f| {
                            let x = &self.plan.fetches[f as usize];
                            x.is_entity() && x.sg == g && x.defer == d && w[f as usize] == from
                        })
                        .collect();
                    if members
                        .iter()
                        .all(|&f| self.push_to(f, to, waiting, &mut w, &mut gr, copies))
                    {
                        waves = w;
                        groups = gr;
                        done = true;
                        break;
                    }
                }
                if done {
                    break;
                }
            }
            if !done {
                break;
            }
        }
        for (f, w) in waves.into_iter().enumerate() {
            self.plan.fetches[f].wave = w;
        }
    }

    /// Fetch `f` to wave `to`, what waits on it pushed later as needed.
    fn push_to(
        &self,
        f: u32,
        to: u32,
        waiting: &FetchDependents,
        w: &mut Vec<u32>,
        groups: &mut FxMap<(SubgraphId, u32, u32), u32>,
        copies: Option<&ReuseIndex>,
    ) -> bool {
        let x = &self.plan.fetches[f as usize];
        if to > self.plan.max_wave {
            return false;
        }
        if copies.is_some_and(|c| self.clash_at(c, f, to, w)) {
            return false;
        }
        let old = (x.sg, x.defer, w[f as usize]);
        if let Some(c) = groups.get_mut(&old) {
            *c -= 1;
            if *c == 0 {
                groups.remove(&old);
            }
        }
        *groups.entry((x.sg, x.defer, to)).or_default() += 1;
        w[f as usize] = to;
        for &d in waiting.of(f) {
            if w[d as usize] > to {
                continue;
            }
            let y = &self.plan.fetches[d as usize];
            let at = w[d as usize];
            let alone = groups.get(&(y.sg, y.defer, at)).copied() == Some(1);
            // the first wave after `to` where it adds no request; else its
            // whole request moves along (still one request)
            let t = (to + 1..=self.plan.max_wave)
                .find(|&t| alone || groups.contains_key(&(y.sg, y.defer, t)));
            let ok = match t {
                Some(t) => self.push_to(d, t, waiting, w, groups, copies),
                None => {
                    let (g, df) = (y.sg, y.defer);
                    let members: Vec<u32> = (0..self.plan.fetches.len() as u32)
                        .filter(|&f| {
                            let x = &self.plan.fetches[f as usize];
                            x.is_entity() && x.sg == g && x.defer == df && w[f as usize] == at
                        })
                        .collect();
                    // a fetch that isn't in a group (a query back at the root) isn't moved
                    // along: it'd run before the one it waits on
                    members.contains(&d)
                        && members.into_iter().all(|m| {
                            w[m as usize] > to
                                || self.push_to(m, to + 1, waiting, w, groups, copies)
                        })
                }
            };
            if !ok {
                return false;
            }
        }
        true
    }

    /// Is path `a` strictly above path `b` (both plain)?
    pub(super) fn above(&self, a: u32, mut b: u32) -> bool {
        while b != 0 {
            b = self.plan.paths.nodes[b as usize].0;
            if b == a {
                return true;
            }
        }
        false
    }
}

/// The fetches made so far, by where they are: asked for again, it's the same fetch
#[derive(Default)]
pub(super) struct FetchMemos {
    entities: FxMap<FetchKey, u32>,
    /// (subgraph, path, parent) of a root query merged in below the root
    queries: FxMap<(SubgraphId, u32, u32), u32>,
    /// the entity fetches of `@defer` blocks
    pub(super) blocks: FxMap<BlockKey, u32>,
    /// `blocks`' for a parent in another part: (key, the parent's part)
    pub(super) apart: FxMap<(BlockKey, u32), u32>,
}

/// An entity fetch outside any `@defer` block
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct FetchKey {
    sg: SubgraphId,
    path: u32,
    parent: u32,
    nth: Nth,
}

/// An entity fetch of a `@defer` block, whichever fetch it's below
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct BlockKey {
    pub(super) block: u32,
    pub(super) sg: SubgraphId,
    pub(super) path: u32,
    pub(super) nth: Nth,
}

/// Which of a subgraph's entity fetches at one place: the plain one, or one of those for fields
/// with `@requires` or a key other subgraphs give (see `requires_fetch`)
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Nth(u32);

impl Nth {
    pub(super) const PLAIN: Self = Nth(0);

    /// `v`: which one of those with `req`, 0 without
    pub(super) fn new(req: bool, v: u32) -> Self {
        debug_assert!(req || v == 0);
        if req {
            Nth(v + 1)
        } else {
            Self::PLAIN
        }
    }
}

impl FetchMemos {
    /// The entity fetch of `sg` at `path` below `parent`, the one without `@requires`
    pub(super) fn plain(&self, sg: SubgraphId, path: u32, parent: u32) -> Option<u32> {
        self.entity(sg, path, parent, Nth::PLAIN)
    }

    pub(super) fn entity(&self, sg: SubgraphId, path: u32, parent: u32, nth: Nth) -> Option<u32> {
        let key = FetchKey {
            sg,
            path,
            parent,
            nth,
        };
        self.entities.get(&key).copied()
    }

    /// Forgets the fetches `keep` is false for
    fn retain(&mut self, keep: impl Fn(u32) -> bool) {
        self.entities.retain(|_, f| keep(*f));
        self.queries.retain(|_, f| keep(*f));
        self.blocks.retain(|_, f| keep(*f));
        self.apart.retain(|_, f| keep(*f));
    }
}

/// What waits on each fetch (`delay_to_batch`), flat.
pub(super) struct FetchDependents {
    start: Vec<u32>,
    list: Vec<u32>,
}

impl FetchDependents {
    fn of(&self, f: u32) -> &[u32] {
        &self.list[self.start[f as usize] as usize..self.start[f as usize + 1] as usize]
    }
}

/// A leaf field a fetch asks for: the same value when it's the same field. In one word, as
/// they're sorted and searched
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Leaf(u32);

impl Leaf {
    const PLAIN: u32 = 1 << 31;

    /// A written field with an alias, arguments or directives, by `Op`'s signature of it
    fn signature(signature: u32) -> Self {
        debug_assert!(signature < Self::PLAIN);
        Leaf(signature)
    }

    /// A field with none of them, by its name
    fn plain(name: u32) -> Self {
        debug_assert!(name < Self::PLAIN);
        Leaf(name | Self::PLAIN)
    }

    /// One of 64 bits; other leaves can have the same one
    fn bit(self) -> u64 {
        1 << (self.0.wrapping_mul(2654435761) >> 26)
    }
}

/// What an entity fetch asks for, as entity reuse compares it (`delay_to_batch`
/// with reuse on).
pub(super) struct ReuseCandidate {
    /// the first wave it can run in
    wave: u32,
    sg: SubgraphId,
    defer: u32,
    ty: TypeId,
    /// every field's `Leaf::bit`, for quick misses
    mask: u64,
    /// sorted
    fields: Vec<Leaf>,
    /// the first wave of a fetch it could copy from (`u32::MAX`: none)
    first: u32,
    /// right below a root fetch: only those count as sources
    top: bool,
}

/// `ReuseCandidate` per fetch, `None` for one without a `conflict` (or more types, object
/// fields), then the entity fetches per (subgraph, block) of those that have one.
pub(super) struct ReuseIndex(
    Vec<Option<ReuseCandidate>>,
    FxMap<(SubgraphId, u32), Vec<u32>>,
);

impl ReuseIndex {
    /// Does `src` ask for everything `copier` does, on the same type?
    fn covers(src: &ReuseCandidate, copier: &ReuseCandidate) -> bool {
        src.sg == copier.sg
            && src.defer == copier.defer
            && src.ty == copier.ty
            && copier.mask & !src.mask == 0
            && copier
                .fields
                .iter()
                .all(|f| src.fields.binary_search(f).is_ok())
    }

    /// Is the one of `a` and `b` ready first the first fetch the other could
    /// copy from, right below a root fetch? Then they never share a request.
    /// Fetches ready in the same wave can't copy from each other: neither is
    /// in the response before the other goes.
    fn conflict(&self, a: u32, b: u32) -> bool {
        let (Some(x), Some(y)) = (&self.0[a as usize], &self.0[b as usize]) else {
            return false;
        };
        let (src, copier) = if x.wave < y.wave { (x, y) } else { (y, x) };
        src.top && src.wave < copier.wave && src.wave <= copier.first && Self::covers(src, copier)
    }
}
