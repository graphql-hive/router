//! Selection nodes: adding fields, aliasing ones that clash, and conditions.

use super::*;

/// What a node has for a field the planner needs there
#[derive(Clone, Copy)]
pub(super) enum Found {
    /// a written leaf: nothing to add
    Written,
    /// this child, whose selection may need more
    Child(u32),
    Missing,
}

/// Walks of a node's children longer than this are remembered (`Planner::ensured`)
const LONG_WALK: u32 = 16;

/// `check_apart`'s walk down to its owners, see `find_levels`
struct LevelWalk {
    /// sorted
    owners: Vec<u32>,
    /// piece roots walked deep already
    walked: Vec<bool>,
    /// (what holds the selection set, its type, subgraph) per owner found
    levels: Vec<(u32, TypeId, SubgraphId)>,
}

impl<'s, 'o> Planner<'s, 'o> {
    /// A planner-added field object types side by side type differently: may need an
    /// alias next to its sibling, which it doesn't get, so the plan isn't run
    #[inline]
    fn typed_apart(&mut self, name: u32, node: u32) {
        if self.s.typed_apart(name) {
            let owner = if self.apart_owner != NONE {
                self.apart_owner
            } else {
                node
            };
            self.apart_at.push(owner);
        }
    }

    /// A planner-added field merging with a same-named one of another type in its selection
    /// set (`n: Int!` under `... on A`, `n: Int` under `... on B`) makes an invalid operation.
    /// Those planner-added fields go under an alias per type instead (`n_<hash>_<tag>`).
    #[cold]
    #[inline(never)]
    pub(super) fn check_apart(&mut self) {
        let mut owners = std::mem::take(&mut self.apart_at);
        owners.sort_unstable();
        owners.dedup();
        // what holds each owner's selection set, with its type and the subgraph it's sent to
        let mut w = LevelWalk {
            owners,
            walked: vec![false; self.plan.nodes.len()],
            levels: Vec::new(),
        };
        for x in &self.plan.fetches {
            let ty = if x.is_entity() {
                NONE
            } else if x.is_nested_query {
                self.s.query
            } else {
                self.plan.root_ty()
            };
            self.find_levels(x.root, (x.root, ty, x.sg), ty, true, false, &mut w);
        }
        let mut levels = w.levels;
        levels.sort_unstable();
        levels.dedup();
        let mut seen = Vec::new();
        let mut clashed = Vec::new();
        for (n, ty, sg) in levels {
            seen.clear();
            clashed.clear();
            self.apart_level(n, ty, sg, &mut seen, &mut clashed);
            for &(name, sig, node) in &seen {
                if node != NONE && clashed.contains(&name) {
                    self.alias_apart(node, name, sig);
                }
            }
        }
    }

    /// Planner-added `name` at `node` gets an alias for its type's signature `sig`.
    fn alias_apart(&mut self, node: u32, name: u32, sig: (TypeId, u16, u8)) {
        if !matches!(self.plan.nodes[node as usize].kind, SelectionKind::Added(_)) {
            return; // aliased already (a piece reached from two places)
        }
        let tag = match self.apart_sigs.iter().position(|&x| x == (name, sig)) {
            Some(i) => i as u32 + 1,
            None => {
                self.apart_sigs.push((name, sig));
                self.apart_sigs.len() as u32
            }
        };
        if !self.plan.apart_tags.contains(&(name, tag)) {
            self.plan.apart_tags.push((name, tag));
        }
        let id = self.req_id(name, "", tag);
        self.plan.nodes[node as usize].kind = SelectionKind::Req(id);
    }

    /// The level (`at`: what holds the selection set, its type, the subgraph) of each of
    /// `w.owners` under `n`, which is in type `ty`, and every level below an owner: a
    /// `@requires` selection adds fields deeper than its owner (`a { b { ... on X { n } } }`).
    /// Walks down through `... on`, conditions and pieces; a field starts a level of its own.
    /// A piece's fields are walked once (`deep` off after that), only its top is walked again
    /// for each place it's used.
    fn find_levels(
        &self,
        n: u32,
        at: (u32, TypeId, SubgraphId),
        ty: TypeId,
        deep: bool,
        owned: bool,
        w: &mut LevelWalk,
    ) {
        let owned = owned || w.owners.binary_search(&n).is_ok();
        if owned {
            w.levels.push(at);
        }
        let (s, op) = (self.s, self.op);
        for c in self.plan.children(n) {
            let name = match self.plan.nodes[c as usize].kind {
                SelectionKind::Field(fid) | SelectionKind::Typed(fid, _) => {
                    op.fields[fid as usize].name
                }
                SelectionKind::Added(name) => name,
                SelectionKind::Req(id) => self.plan.reqf[id as usize].0,
                SelectionKind::On(t) => {
                    self.find_levels(c, at, t, deep, owned, w);
                    continue;
                }
                SelectionKind::Inline(iid) => {
                    let t = op.inlines[iid as usize]
                        .cond
                        .and_then(|cs| s.type_by_name(op.text(cs)))
                        .unwrap_or(ty);
                    self.find_levels(c, at, t, deep, owned, w);
                    continue;
                }
                SelectionKind::Cond(_) | SelectionKind::Not(_) | SelectionKind::NoneOf(_) => {
                    self.find_levels(c, at, ty, deep, owned, w);
                    continue;
                }
                SelectionKind::Spread(v, _) => {
                    let x = &self.plan.variants[v as usize];
                    let deep = deep && !std::mem::replace(&mut w.walked[x.root as usize], true);
                    self.find_levels(x.root, at, x.ty, deep, owned, w);
                    continue;
                }
                SelectionKind::Shared(root, t) | SelectionKind::Unit(root, t) => {
                    let deep = deep && !std::mem::replace(&mut w.walked[root as usize], true);
                    self.find_levels(root, at, t, deep, owned, w);
                    continue;
                }
                SelectionKind::Root => continue,
            };
            if !deep || self.plan.nodes[c as usize].first_child == NONE {
                continue;
            }
            let t = if ty == NONE {
                NONE
            } else {
                s.field(ty, name).map_or(NONE, |f| s.fields[f as usize].ret)
            };
            self.find_levels(c, (c, t, at.2), t, true, owned, w);
        }
    }

    /// The fields at `n`'s level, through `... on`, conditions and pieces: (name, type in
    /// subgraph `sg`, the node when planner-added). Names an added field clashes on go to
    /// `clashed`.
    fn apart_level(
        &mut self,
        n: u32,
        ty: TypeId,
        sg: SubgraphId,
        seen: &mut Vec<(u32, (TypeId, u16, u8), u32)>,
        clashed: &mut Vec<u32>,
    ) {
        let (s, op) = (self.s, self.op);
        let mut c = self.plan.nodes[n as usize].first_child;
        while c != NONE {
            let (name, added) = match self.plan.nodes[c as usize].kind {
                SelectionKind::Field(fid) => {
                    let f = &op.fields[fid as usize];
                    // an aliased one has its own response key
                    let name = if f.alias.is_none() { f.name } else { NONE };
                    (name, false)
                }
                SelectionKind::Added(name) => (name, true),
                SelectionKind::Req(_) | SelectionKind::Typed(..) => (NONE, false),
                SelectionKind::On(t) => {
                    self.apart_level(c, t, sg, seen, clashed);
                    (NONE, false)
                }
                SelectionKind::Inline(iid) => {
                    let t = op.inlines[iid as usize]
                        .cond
                        .and_then(|cs| s.type_by_name(op.text(cs)))
                        .unwrap_or(ty);
                    self.apart_level(c, t, sg, seen, clashed);
                    (NONE, false)
                }
                SelectionKind::Cond(_) | SelectionKind::Not(_) | SelectionKind::NoneOf(_) => {
                    self.apart_level(c, ty, sg, seen, clashed);
                    (NONE, false)
                }
                SelectionKind::Spread(v, _) => {
                    let (root, t) = (
                        self.plan.variants[v as usize].root,
                        self.plan.variants[v as usize].ty,
                    );
                    self.apart_level(root, t, sg, seen, clashed);
                    (NONE, false)
                }
                SelectionKind::Shared(root, t) | SelectionKind::Unit(root, t) => {
                    self.apart_level(root, t, sg, seen, clashed);
                    (NONE, false)
                }
                SelectionKind::Root => (NONE, false),
            };
            // only names some sibling types type differently can clash
            if name != NONE && ty != NONE && s.typed_apart(name) {
                if let Some(fd) = s.field(ty, name) {
                    let sig = s.shape_in(fd, sg);
                    let clash = seen
                        .iter()
                        .any(|&(m, g, a)| m == name && g != sig && (a != NONE || added));
                    if clash && !clashed.contains(&name) {
                        clashed.push(name);
                    }
                    seen.push((name, sig, if added { c } else { NONE }));
                }
            }
            c = self.plan.nodes[c as usize].next_sibling;
        }
    }

    /// The node for planner-added field `n(args)` under `node`.
    pub(super) fn field_here(&mut self, node: u32, n: u32, args: &str, leaf: bool) -> u32 {
        self.typed_apart(n, node);
        if !args.is_empty() || self.plan.is_alias(n) {
            let id = self.req_id(n, args, 0);
            return self.get_or_append_child(node, SelectionKind::Req(id));
        }
        if let Some(c) = (!leaf).then(|| self.written_plain(node, n)).flatten() {
            return c;
        }
        self.get_or_append_child(node, SelectionKind::Added(n))
    }

    /// A child of `node` written as plain `n` (no alias, arguments or @include / @skip): what
    /// we need of `n` goes under it instead of a second copy
    fn written_plain(&self, node: u32, n: u32) -> Option<u32> {
        let mut c = self.plan.nodes[node as usize].first_child;
        while c != NONE {
            if let SelectionKind::Field(fid) = self.plan.nodes[c as usize].kind {
                let f = &self.op.fields[fid as usize];
                if f.name == n && f.alias.is_none() && f.args.0 == f.args.1 && f.dirs.0 == f.dirs.1
                {
                    return Some(c);
                }
            }
            c = self.plan.nodes[c as usize].next_sibling;
        }
        None
    }

    /// Response key id for a planner-added field (in paths): the operation's
    /// own key when it has one, else one of ours past it.
    pub(super) fn key_id(&mut self, n: u32, args: &str) -> u32 {
        let name = self.plan.added_key(n, args);
        if let Some(k) = self.op.keys.get(&name) {
            return k;
        }
        if let Some(&k) = self.extra_ids.get(&name) {
            return k;
        }
        let k = EXTRA_KEY + self.plan.extra_keys.len() as u32;
        self.plan.extra_keys.push(name.clone());
        self.extra_ids.insert(name, k);
        k
    }

    #[cold]
    #[inline(never)]
    pub(super) fn under_dirs(&mut self, c: SelectionContext, dirs: Span) -> SelectionContext {
        let mut conds = c.conds;
        for span in cond_dirs(self.op, dirs) {
            conds = self.push_cond(Guard::dirs(span), conds);
        }
        SelectionContext { conds, ..c }
    }

    pub(super) fn find_cond(&mut self, parent: u32, guard: Guard) -> u32 {
        if let Some(c) = self.cond_child(parent, guard) {
            return c;
        }
        self.append_node(parent, guard.wrapper())
    }

    /// The child of `parent` for `guard` (directives written the same), if there is one
    pub(super) fn cond_child(&self, parent: u32, guard: Guard) -> Option<u32> {
        let guard = guard.kind();
        let want = |kind| match (kind, guard) {
            (SelectionKind::NoneOf(k), GuardKind::NoneOf(j)) => k == j,
            (SelectionKind::Cond(a), GuardKind::Dirs(b)) => {
                super::super::cond::same_dir(self.op.text(a), self.op.text(b))
            }
            _ => false,
        };
        self.plan
            .children(parent)
            .find(|&c| want(self.plan.nodes[c as usize].kind))
    }

    /// Are these the same condition, wherever it's written?
    pub(super) fn same_guard(&self, a: Guard, b: Guard) -> bool {
        match (a.kind(), b.kind()) {
            (GuardKind::NoneOf(a), GuardKind::NoneOf(b)) => a == b,
            (GuardKind::Dirs(a), GuardKind::Dirs(b)) => {
                super::super::cond::same_dir(self.op.text(a), self.op.text(b))
            }
            _ => false,
        }
    }

    /// `node`, under the conditions of the field required fields are fetched for
    pub(super) fn under_req_conds(&mut self, mut node: u32) -> u32 {
        for guard in self.cond_list(self.req.conds) {
            node = self.find_cond(node, guard);
        }
        if self.req.dirs.0 != self.req.dirs.1 {
            for span in cond_dirs(self.op, self.req.dirs) {
                node = self.find_cond(node, Guard::dirs(span));
            }
        }
        node
    }

    pub(super) fn push_cond(&mut self, guard: Guard, parent: u32) -> u32 {
        self.plan.conds.push((guard, parent));
        self.plan.conds.len() as u32 - 1
    }

    pub(super) fn chain_onto(&mut self, e: u32, base: u32) -> u32 {
        if e == NONE {
            return base;
        }
        let (guard, parent) = self.plan.conds[e as usize];
        let p = self.chain_onto(parent, base);
        self.push_cond(guard, p)
    }

    /// Outermost first.
    pub(super) fn cond_list(&self, mut e: u32) -> Vec<Guard> {
        let mut v = Vec::new();
        while e != NONE {
            v.push(self.plan.conds[e as usize].0);
            e = self.plan.conds[e as usize].1;
        }
        v.reverse();
        v
    }

    /// Makes sure `name { sub }` is selected under `node`.
    pub(super) fn ensure(&mut self, node: u32, name: u32, sub: &KeySel) {
        if self.plan.is_alias(name) {
            return self.ensure_aliased(node, name, "", sub);
        }
        let key = (node, name, sub.is_empty());
        // empty unless a node had many children: small operations never hash
        let known = if self.ensured.is_empty() {
            None
        } else {
            self.ensured.get(&key).copied()
        };
        let found = match known {
            Some(found) => found,
            None => self.ensure_walk(key, sub),
        };
        let child = match found {
            Found::Written => return,
            Found::Child(c) => c,
            Found::Missing => {
                self.typed_apart(name, node);
                let c = self.append_node(node, SelectionKind::Added(name));
                if let Some(known) = self.ensured.get_mut(&key) {
                    *known = Found::Child(c);
                }
                c
            }
        };
        self.ensure_sub(child, sub);
    }

    /// `ensure`'s walk of `node`'s children. A long one is remembered in `ensured`.
    fn ensure_walk(&mut self, key: (u32, u32, bool), sub: &KeySel) -> Found {
        let (node, name, _) = key;
        let mut found = Found::Missing;
        let mut steps = 0;
        let mut c = self.plan.nodes[node as usize].first_child;
        while c != NONE {
            steps += 1;
            match self.plan.nodes[c as usize].kind {
                SelectionKind::Added(n) if n == name => {
                    found = Found::Child(c);
                    break;
                }
                SelectionKind::Field(fid) => {
                    let f = &self.op.fields[fid as usize];
                    let same = f.name == name && f.alias.is_none() && f.args.0 == f.args.1;
                    // one under @include / @skip may not be there; a leaf is done, one with a
                    // selection gets what's missing added under it
                    if same && f.dirs.0 == f.dirs.1 {
                        found = if sub.is_empty() {
                            Found::Written
                        } else {
                            Found::Child(c)
                        };
                        break;
                    }
                    // a written field already uses the key's name as its response key
                    if !same && self.op.keys.name(f.key) == self.s.names.name(name) {
                        self.record_issue(IssueKind::AddedKeyClashesWithAlias, NONE, name);
                    }
                }
                _ => {}
            }
            c = self.plan.nodes[c as usize].next_sibling;
        }
        if steps > LONG_WALK {
            // `Missing` is replaced once the caller adds the child
            self.ensured.insert(key, found);
        }
        found
    }

    /// `ensure` for a field with arguments (as written, "" for none): it's
    /// added aliased (see `req_alias`).
    fn ensure_field_with_args(&mut self, node: u32, name: u32, args: &str, sub: &KeySel) {
        if args.is_empty() {
            return self.ensure(node, name, sub);
        }
        self.ensure_aliased(node, name, args, sub);
    }

    fn ensure_aliased(&mut self, node: u32, name: u32, args: &str, sub: &KeySel) {
        self.typed_apart(name, node);
        let id = self.req_id(name, args, 0);
        let c = self.get_or_append_child(node, SelectionKind::Req(id));
        self.ensure_sub(c, sub);
    }

    fn req_id(&mut self, name: u32, args: &str, tag: u32) -> u32 {
        let key = (name, bare_args(args), tag);
        if let Some(&id) = self.req_ids.get(&key) {
            return id;
        }
        self.plan.reqf.push((name, args.to_string(), tag));
        let id = self.plan.reqf.len() as u32 - 1;
        self.req_ids.insert(key, id);
        self.give_alias(id);
        id
    }

    /// Hands `reqf[id]` its alias. Two different arguments can hash the same: the later one
    /// tries the next seeds until it gets an alias nobody has
    fn give_alias(&mut self, id: u32) {
        loop {
            let (nm, args, tag) = &self.plan.reqf[id as usize];
            let mut alias = String::new();
            let seed = self
                .plan
                .push_req_alias(&mut alias, self.s.names.name(*nm), args, *tag);
            let Some(&other) = self.given_aliases.get(&alias) else {
                self.given_aliases.insert(alias, id);
                return;
            };
            debug_assert_ne!(other, id);
            let next = seed + 1;
            match self.plan.alias_seeds.iter_mut().find(|x| x.0 == id) {
                Some(x) => x.1 = next,
                None => self.plan.alias_seeds.push((id, next)),
            }
        }
    }

    /// The fields of `sub` under `node`, `... on T` parts included.
    pub(super) fn ensure_sub(&mut self, node: u32, sub: &KeySel) {
        for (i, (n, s2)) in sub.fields.iter().enumerate() {
            self.ensure_field_with_args(node, *n, sub.fargs.get(i).map_or("", |a| a.as_str()), s2);
        }
        if sub.on.is_empty() {
            return;
        }
        self.ensure(node, self.s.typename, &KeySel::default());
        for (tn, s2) in &sub.on {
            let Some(&t) = self.s.type_of_name.get(tn) else {
                continue;
            };
            let on = self.get_or_append_child(node, SelectionKind::On(t));
            self.ensure_sub(on, s2);
        }
    }
}

impl<'s, 'o> Plan<'s, 'o> {
    pub fn key_name(&self, k: u32) -> &str {
        if k >= EXTRA_KEY {
            return &self.extra_keys[(k - EXTRA_KEY) as usize];
        }
        self.op.keys.name(k)
    }

    /// Does the operation use name `n` as a response key for something else?
    pub fn is_alias(&self, n: u32) -> bool {
        bit(&self.alias_bits, n)
    }

    /// Response key of a planner-added field: aliased with arguments, or
    /// when the operation uses its name for something else (`is_alias`).
    pub fn added_key(&self, n: u32, args: &str) -> String {
        let name = self.s.names.name(n);
        if args.is_empty() && !self.is_alias(n) {
            return name.to_string();
        }
        self.req_alias(name, args, 0)
    }

    /// Response key of a planner-added field with arguments: its name and a hash
    /// of the arguments, so two of them (or a written one) never clash.
    pub fn req_alias(&self, name: &str, args: &str, tag: u32) -> String {
        let mut out = String::new();
        self.push_req_alias(&mut out, name, args, tag);
        out
    }

    /// `req_alias` written onto `out`. `tag`: which type a field typed differently by
    /// sibling types is aliased for (see `check_apart`), 0 for none. Gives back the hash seed
    pub fn push_req_alias(&self, out: &mut String, name: &str, args: &str, tag: u32) -> u32 {
        let start = out.len();
        let mut seed = self.first_seed(name, args, tag);
        loop {
            push_seeded_alias(out, name, args, tag, seed);
            // the operation wrote that key itself, or it's a field name the planner may
            // select right beside it: try another hash
            let key = &out[start..];
            let written = self.keys_like_ours && self.op.keys.get(key).is_some();
            let schema = self.s.names_like_ours && self.s.names.get(key).is_some();
            if !written && !schema {
                return seed;
            }
            out.truncate(start);
            seed += 1;
        }
    }

    /// The seed `push_req_alias` starts from: 0, unless `give_alias` moved that requirement on
    fn first_seed(&self, name: &str, args: &str, tag: u32) -> u32 {
        if self.alias_seeds.is_empty() {
            return 0;
        }
        let same = |&&(id, _): &&(u32, u32)| {
            let (nm, a, t) = &self.reqf[id as usize];
            *t == tag && self.s.names.name(*nm) == name && same_arg_text(a, args)
        };
        self.alias_seeds.iter().find(same).map_or(0, |x| x.1)
    }
}
