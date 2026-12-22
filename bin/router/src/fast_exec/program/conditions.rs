//! Run conditions: interned atoms over the variables and @defer blocks.

use super::*;

impl<'a, 's, 'o> Builder<'a, 's, 'o> {
    /// When the fetches run, as condition ids.
    pub(super) fn when(&mut self, fetches: &[u32]) -> RunConditions {
        let mut roots = Vec::new();
        for &f in fetches {
            self.collect_activation_roots(f, &mut roots);
        }
        self.when_of(roots)
    }

    /// The selections that make fetch `f` run: its own, or for a fetch of keys only
    /// (`cond::keys_only`) those of the fetches that need it
    pub(super) fn collect_activation_roots(&self, f: u32, out: &mut Vec<u32>) {
        let p = self.p;
        let root = p.fetches[f as usize].root;
        if !cond::keys_only(p, root) {
            return out.push(root);
        }
        let start = out.len();
        for (g, x) in p.fetches.iter().enumerate() {
            if x.parent == f || x.extra_dependencies.contains(&f) {
                self.collect_activation_roots(g as u32, out);
            }
        }
        if out.len() == start {
            out.push(root);
        }
    }

    /// When entities of `types` are asked anything: the `... on T` parts of the fetches
    /// that match them.
    pub(super) fn rep_when(&mut self, fetches: &[u32], types: &[TypeId]) -> RunConditions {
        // A fetch that isn't split by type runs under its own condition, which covers it.
        let Some(parts) = self.rep_parts(fetches, types) else {
            return RunConditions::ALWAYS;
        };
        self.when_of(parts)
    }

    /// `rep_when` for entities of one object type: escaped fields asked for only on other
    /// object types don't count.
    pub(super) fn obj_when(&mut self, fetches: &[u32], obj: TypeId) -> RunConditions {
        // A fetch that isn't split by type runs under its own condition, which covers it.
        let Some(parts) = self.rep_parts(fetches, &[obj]) else {
            return RunConditions::ALWAYS;
        };
        let w = cond::any_of_for(self.p, parts, &[obj]);
        self.when_from(w)
    }

    /// The `... on T` parts of the fetches that match `types`, `None` when a fetch isn't split
    /// by type (its own condition covers it).
    pub(super) fn rep_parts(&self, fetches: &[u32], types: &[TypeId]) -> Option<Vec<u32>> {
        let (p, s) = (self.p, self.s);
        let mut parts = Vec::new();
        for &f in fetches {
            for c in p.children(p.fetches[f as usize].root) {
                let SelectionKind::On(t) = p.nodes[c as usize].kind else {
                    return None; // not split by type: the fetch's own condition covers it
                };
                let hit = |t: &TypeId| types.binary_search(t).is_ok();
                if hit(&t) || s.possible_all(t).iter().any(hit) {
                    parts.push(c);
                }
            }
        }
        Some(parts)
    }

    pub(super) fn when_of(&mut self, nodes: impl IntoIterator<Item = u32>) -> RunConditions {
        let w = cond::any_of(self.p, nodes);
        self.when_from(w)
    }

    pub(super) fn when_from(&mut self, w: cond::RunsWhen) -> RunConditions {
        let chains = match w {
            RunWhen::Always => return RunConditions::ALWAYS,
            RunWhen::Never => return RunConditions::new(RunWhen::Never),
            RunWhen::AnyOf(chains) => chains,
        };
        let mut ids: Vec<u32> = Vec::with_capacity(chains.len());
        for chain in chains {
            let id = self.cond_of(&chain);
            if id == 0 {
                return RunConditions::ALWAYS;
            }
            if id != NEVER && !ids.contains(&id) {
                ids.push(id);
            }
        }
        if ids.is_empty() {
            return RunConditions::new(RunWhen::Never);
        }
        RunConditions::new(RunWhen::AnyOf(ids))
    }

    pub(super) fn cond_of(&mut self, chain: &[cond::Atom]) -> u32 {
        let mut atoms: Vec<Atom> = chain
            .iter()
            .map(|a| Atom::Var {
                id: self.var_id(a.var),
                want: a.want,
            })
            .collect();
        self.intern_cond(&mut atoms)
    }

    pub(super) fn var_id(&mut self, name: &str) -> u16 {
        if let Some(i) = self.vars.iter().position(|v| &*v.name == name) {
            return i as u16;
        }
        // not declared: never true
        self.vars.push(Var {
            name: name.into(),
            json_key: json_key(name),
            default_bool: None,
            none_of: None,
            defer_none: false,
        });
        (self.vars.len() - 1) as u16
    }

    pub(super) fn intern_cond(&mut self, atoms: &mut Vec<Atom>) -> u32 {
        atoms.sort_unstable();
        atoms.dedup();
        debug_assert!(
            self.blocks_on_one_chain(atoms),
            "a condition's blocks nest, innermost last: {atoms:?}"
        );
        // `$a` and `!$a` never both hold
        let contradicts = |w: &[Atom]| matches!((w[0], w[1]), (Atom::Var { id: a, .. }, Atom::Var { id: b, .. }) if a == b);
        if atoms.windows(2).any(contradicts) {
            return NEVER;
        }
        if let Some(&id) = self.scratch.cond_ids.get(atoms) {
            return id;
        }
        let id = self.conds.len() as u32;
        self.conds.push(atoms.clone().into());
        self.scratch.cond_ids.insert(atoms.clone(), id);
        id
    }

    /// Whether the blocks among sorted `atoms` nest, each one inside the one before it. The
    /// run and the writers take a condition's last atom as its innermost block (`innermost`)
    /// and its other blocks as that block's parents, so a field whose last block isn't
    /// deferred is in the primary part only when none of the others is either.
    fn blocks_on_one_chain(&self, atoms: &[Atom]) -> bool {
        let mut blocks = atoms.iter().filter_map(|a| match *a {
            Atom::Deferred(block) => Some(block),
            Atom::Var { .. } => None,
        });
        let Some(mut outer) = blocks.next() else {
            return true;
        };
        for inner in blocks {
            let mut ancestor = self.blocks[inner as usize].parent;
            loop {
                match ancestor {
                    Part::Deferred(b) if b == outer => break,
                    Part::Deferred(b) => ancestor = self.blocks[b as usize].parent,
                    Part::Primary => return false,
                }
            }
            outer = inner;
        }
        true
    }

    /// `a` and `b`
    pub(crate) fn and(&mut self, a: u32, b: u32) -> u32 {
        if a == NEVER || b == NEVER {
            return NEVER;
        }
        if a == 0 {
            return b;
        }
        if b == 0 || a == b {
            return a;
        }
        let mut atoms: Vec<Atom> = self.conds[a as usize]
            .iter()
            .chain(self.conds[b as usize].iter())
            .copied()
            .collect();
        self.intern_cond(&mut atoms)
    }

    /// `cond` with the block of the `@defer` in `dirs`, when there's one: the fragment `frag`
    /// sits under `cond`, its fields are written in the block's part. Its anchor goes to
    /// `anchors`, the layout's.
    pub(crate) fn defer_block(
        &mut self,
        frag: FragRef,
        dirs: Span,
        cond: u32,
        types: u32,
        anchors: &mut Vec<crate::executor::projection::plan::layout::DeferAnchor>,
    ) -> u32 {
        if dirs.0 == dirs.1 {
            return cond;
        }
        let Some((label, var)) = defer_dir(self.op.text(dirs)) else {
            return cond;
        };
        let parent = innermost(&self.conds[cond as usize]);
        let block = match self.block_ids.get(&(frag, parent)) {
            Some(&b) => b,
            None => {
                let var = var.map(|v| self.var_id(v));
                let b = self.blocks.len() as u32;
                self.blocks.push(DeferBlock {
                    parent,
                    frag,
                    label,
                    var,
                    conds: Vec::new(),
                });
                self.block_ids.insert((frag, parent), b);
                b
            }
        };
        if !self.blocks[block as usize].conds.contains(&cond) {
            self.blocks[block as usize].conds.push(cond);
        }
        anchors.push(crate::executor::projection::plan::layout::DeferAnchor {
            block,
            cond: std::num::NonZeroU32::new(cond),
            types: std::num::NonZeroU32::new(types),
        });
        let atom = self.intern_cond(&mut vec![Atom::Deferred(block as u16)]);
        self.and(cond, atom)
    }

    /// The condition of the `@include`/`@skip` in `dirs`.
    pub(crate) fn dirs(&mut self, dirs: Span) -> u32 {
        use crate::query_planner::planner::cond::{parse_dir, Value};
        if dirs.0 == dirs.1 {
            return 0;
        }
        let mut atoms = Vec::new();
        for span in crate::query_planner::planner::plan::cond_dirs(self.op, dirs) {
            match parse_dir(self.op.text(span)) {
                Some((include, Value::Var(var))) => atoms.push(Atom::Var {
                    id: self.var_id(var),
                    want: include,
                }),
                Some((include, Value::Lit(v))) if v != include => return NEVER,
                _ => {}
            }
        }
        if atoms.is_empty() {
            return 0;
        }
        self.intern_cond(&mut atoms)
    }

    /// The names of the types that set context `cx`, and of their object types
    #[cold]
    pub(super) fn ctx_type_set(&mut self, cx: u32) -> u32 {
        let s = self.s;
        let mut names: Vec<Box<[u8]>> = Vec::new();
        for (&t, cxs) in s.ctx_of.iter() {
            if !cxs.contains(&cx) {
                continue;
            }
            names.push(quoted(s.type_name(t)));
            for &o in s.possible_all(t) {
                names.push(quoted(s.type_name(o)));
            }
        }
        names.sort();
        names.dedup();
        let id = self.type_sets.len() as u32;
        self.type_sets.push(names.into());
        id
    }

    /// `Step::on` for a step under type condition `on`, `NONE` for none
    pub(super) fn type_filter(&mut self, on: TypeId) -> u32 {
        if on == NONE {
            NO_SET
        } else {
            self.type_set(on)
        }
    }

    /// The names of `t` and its object types
    pub(super) fn type_set(&mut self, t: TypeId) -> u32 {
        if let Some(&id) = self.scratch.type_set_ids.get(&t) {
            return id;
        }
        let s = self.s;
        let mut names: Vec<Box<[u8]>> = vec![quoted(s.type_name(t))];
        for &o in s.possible_all(t) {
            if o != t {
                names.push(quoted(s.type_name(o)));
            }
        }
        let id = self.type_sets.len() as u32;
        self.type_sets.push(names.into());
        self.scratch.type_set_ids.insert(t, id);
        id
    }
}
