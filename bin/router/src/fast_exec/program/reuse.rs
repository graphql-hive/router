//! Entity reuse: which fetched entities an alias can copy instead of asking for them again.

use super::*;

impl<'a, 's, 'o> Builder<'a, 's, 'o> {
    /// Where an alias can copy its entities from, among what the fetches in `from` put in the
    /// response. The fetches it copies from go in `used`. ponytail: leaf fields only, one
    /// representation type, no conditional selections on the way; anything else asks the
    /// subgraph as before.
    pub(super) fn reuse(
        &mut self,
        fetches: &[u32],
        class: u32,
        reps: &[RepresentationTemplate],
        from: &[u32],
        earlier: &[u32],
        used: &mut Vec<u32>,
    ) -> Option<Box<Reuse>> {
        let (p, s) = (self.p, self.s);
        if reps.len() != 1 || (from.is_empty() && earlier.is_empty()) {
            return None;
        }
        // a @fromContext fetch asks with values from where it sits, copied ones could be wrong
        if fetches
            .iter()
            .any(|&f| !p.fetches[f as usize].ctx.is_empty())
        {
            return None;
        }
        let mut wanted: Vec<Leaf<'a>> = Vec::new();
        let mut nodes = Vec::new();
        for &f in fetches {
            nodes.clear();
            let first = p.nodes[p.fetches[f as usize].root as usize].first_child;
            self.children_through_on(first, None, true, &mut nodes)?;
            for &n in &nodes {
                let leaf = self.leaf(n, NONE, 0)?;
                if leaf.key != "__typename" && !wanted.iter().any(|w| w.key == leaf.key) {
                    wanted.push(leaf);
                }
            }
        }
        if wanted.is_empty() {
            return None;
        }
        let target_keys = &self.classes_out[class as usize].keys;
        let copy: Vec<u16> = wanted
            .iter()
            .map(|w| Key::index_in(target_keys, w.key))
            .collect();
        if copy.contains(&NO_FIELD) {
            return None;
        }
        // the representation's fields, by key: leaves only
        let fetch = &p.fetches[fetches[0] as usize];
        let rep = &fetch.reps[0];
        let flat = |sel: &KeySel| {
            sel.on.is_empty()
                && sel
                    .fields
                    .iter()
                    .all(|(_, sub)| sub.fields.is_empty() && sub.on.is_empty())
        };
        let key_sel = &s.ty(rep.ty).keys[rep.key as usize].sel;
        if !flat(key_sel) {
            return None;
        }
        let mut rep_keys: Vec<&str> = key_sel
            .fields
            .iter()
            .map(|(n, _)| s.names.name(*n))
            .collect();
        for q in &rep.requiring_fields {
            let sel = &s.requires[&(*q, fetch.sg)];
            if !flat(sel) {
                return None;
            }
            rep_keys.extend(sel.fields.iter().map(|(n, _)| s.names.name(*n)));
        }
        let types = &reps[0].types;
        // (fetch with the wanted fields, its position, fetch with the representation's fields
        // there); paths get built only for the ones that make it
        let mut found: Vec<(u32, usize, u32)> = Vec::new();
        // `earlier`: root fetches whole, and `n + f` for just the objects at entity fetch
        // `f`'s own path (the planner keeps apart only entity fetches a later one copies from)
        let n = p.fetches.len() as u32;
        let all = from.iter().copied();
        for slot in all.chain(earlier.iter().copied()) {
            self.positions_of(slot);
            let Some(len) = self.positions[slot as usize].as_ref().map(|x| x.at.len()) else {
                continue;
            };
            for i in 0..len {
                let at = &self.positions[slot as usize].as_ref().unwrap().at[i];
                if !types.iter().all(|t| at.possible.contains(t)) {
                    continue;
                }
                let leaves = self.leaves_at(slot, i);
                let holds = wanted.iter().all(|w| {
                    leaves
                        .iter()
                        .any(|l| l.owned && l.key == w.key && l.name == w.name && l.args == w.args)
                });
                if !holds {
                    continue;
                }
                let has_keys = rep_keys.iter().all(|k| {
                    *k == "__typename" || leaves.iter().any(|l| l.key == *k && l.args.is_empty())
                });
                if has_keys {
                    found.push((slot, i, slot));
                    continue;
                }
                // objects at an entity fetch's own path: their keys came in the
                // representations, from the parent fetch's objects at the same path
                if slot < n {
                    continue;
                }
                let parent = p.fetches[(slot - n) as usize].parent;
                let j = self.parent_at(slot, parent);
                if j == NONE {
                    continue;
                }
                let leaves = self.leaves_at(parent, j as usize);
                let has_keys = rep_keys.iter().all(|k| {
                    *k == "__typename" || leaves.iter().any(|l| l.key == *k && l.args.is_empty())
                });
                if has_keys {
                    found.push((slot, i, parent));
                }
            }
        }
        let pos = |f: u32| self.positions[f as usize].as_ref().unwrap();
        let describe = self.describe;
        let found: Vec<(u32, Segs<'a>, Vec<u8>, u32)> = found
            .into_iter()
            .map(|(f, i, k)| {
                let lists = if describe {
                    pos(f).lists(i)
                } else {
                    Vec::new()
                };
                (f, pos(f).path(i), lists, k)
            })
            .collect();
        let mut sources = Vec::new();
        let mut described_sources = Vec::new();
        for (f, segs, lists, k) in found {
            let Some((path, c)) = self.path_of(&segs) else {
                continue;
            };
            let keys = &self.classes_out[c as usize].keys;
            let src_copy: Vec<u16> = wanted.iter().map(|w| Key::index_in(keys, w.key)).collect();
            if src_copy.contains(&NO_FIELD) {
                continue;
            }
            let typename = self.classes_out[c as usize].typename;
            // the representation's fields as found under the source: only the fields of
            // `reps` matter here, and the alias has a single one
            let mut src_fields = Vec::new();
            self.rep_fields(key_sel, c, false, &mut src_fields);
            for q in &rep.requiring_fields {
                let sel = &s.requires[&(*q, fetch.sg)];
                self.rep_fields(sel, c, true, &mut src_fields);
                let mut types = s.possible_all(rep.ty).to_vec();
                types.push(rep.ty);
                self.rep_top_on(sel, &types, c, &mut src_fields);
            }
            if src_fields
                .iter()
                .any(|f| f.field == NO_FIELD || !f.fallback_cells.is_empty())
            {
                continue;
            }
            // slots past the fetches stand for the fetch `slot - n`
            for x in [f % n, k % n] {
                if !used.contains(&x) {
                    used.push(x);
                }
            }
            sources.push(ReuseSource {
                path,
                typename,
                reps: Box::new([src_fields.into()]),
                copy: src_copy.into(),
            });
            if describe {
                let steps = segs.iter().zip(&lists).map(|(&(key, on), &list)| {
                    let on = (on != NONE).then(|| s.type_name(on).into());
                    (key.into(), on, list)
                });
                described_sources.push(steps.collect());
            }
        }
        if sources.is_empty() {
            return None;
        }
        if describe {
            self.last_described = Some(DescribedReuse {
                request: 0,
                alias: 0,
                ty: s.type_name(rep.ty).into(),
                sources: described_sources,
                copy: wanted
                    .iter()
                    .map(|w| (w.key.into(), s.names.name(w.name).into()))
                    .collect(),
            });
        }
        Some(Box::new(Reuse {
            copy: copy.into(),
            sources: sources.into(),
        }))
    }

    pub(super) fn pos(&self, slot: u32) -> &Positions<'a> {
        self.positions[slot as usize].as_ref().unwrap()
    }

    /// Where the parent fetch's objects sit at an own-path slot's path, found once
    pub(super) fn parent_at(&mut self, slot: u32, parent: u32) -> u32 {
        if let Some(j) = self.pos(slot).parent_at {
            return j;
        }
        self.positions_of(parent);
        let (own, par) = (self.pos(slot), self.pos(parent));
        let j = (0..par.at.len())
            .find(|&j| Positions::same_path(own, 0, par, j))
            .map_or(NONE, |j| j as u32);
        self.positions[slot as usize].as_mut().unwrap().parent_at = Some(j);
        j
    }

    /// The leaf fields at position `i` of `slot`, found once
    pub(super) fn leaves_at(&mut self, slot: u32, i: usize) -> &[Leaf<'a>] {
        // taken out while its leaves fill in, put back below
        let mut positions = self.positions[slot as usize].take().unwrap();
        let at = &positions.at[i];
        let (start, end) = match at.leaves {
            Some(r) => r,
            None => {
                let (first, ret, sg, possible) = (at.first, at.ret, at.sg, at.possible);
                let mut nodes = Vec::new();
                let _ = self.children_through_on(first, Some(possible), false, &mut nodes);
                let start = positions.leaves.len() as u32;
                positions
                    .leaves
                    .extend(nodes.iter().filter_map(|&c| self.leaf(c, ret, sg)));
                let r = (start, positions.leaves.len() as u32);
                positions.at[i].leaves = Some(r);
                r
            }
        };
        let positions = self.positions[slot as usize].insert(positions);
        &positions.leaves[start as usize..end as usize]
    }

    /// The object positions fetch `f` fills, found once
    pub(super) fn positions_of(&mut self, f: u32) {
        let n = self.p.fetches.len();
        if self.positions.len() < 2 * n {
            self.positions.resize_with(2 * n, || None);
        }
        if self.positions[f as usize].is_some() {
            return;
        }
        let p = self.p;
        // slots past the fetches: an entity fetch's own path only, see `reuse`
        if f as usize >= n {
            let x = &p.fetches[f as usize - n];
            let mut out = Positions::default();
            for (k, list, on) in p.paths.segments(x.path) {
                out.segs.push((p.key_name(k), on));
                out.seg_lists.push(list);
            }
            if let (true, Some(seg)) = (x.reps.len() == 1, out.segs.pop()) {
                out.at.push(Position {
                    parent: NONE,
                    seg,
                    list: out.seg_lists.pop().unwrap_or(0),
                    possible: x.reps[0].types(),
                    first: p.nodes[x.root as usize].first_child,
                    ret: x.reps[0].ty,
                    sg: x.sg,
                    leaves: None,
                });
            }
            self.positions[f as usize] = Some(out);
            return;
        }
        let x = &p.fetches[f as usize];
        let ty = if x.parent == NONE { p.root_ty() } else { NONE };
        let mut out = Positions::default();
        for (k, list, on) in p.paths.segments(x.path) {
            out.segs.push((p.key_name(k), on));
            out.seg_lists.push(list);
        }
        self.find_positions(
            p.nodes[x.root as usize].first_child,
            ty,
            NONE,
            x.sg,
            NONE,
            &mut out,
        );
        self.positions[f as usize] = Some(out);
    }

    /// The nodes from `n` on, with `... on T` wrappers and selections planned once opened.
    /// Anything else that wraps fields (conditions): `None` when `strict`, else left out (a
    /// source may hold less than it shows, never more). With `objs` (the objects the position
    /// can hold), a type condition that doesn't take all of them is left out too: its fields
    /// are there for some of the objects only, so they can't count for the position.
    pub(super) fn children_through_on(
        &self,
        mut n: u32,
        objs: Option<&[TypeId]>,
        strict: bool,
        out: &mut Vec<u32>,
    ) -> Option<()> {
        let (p, s) = (self.p, self.s);
        let covers = |t: TypeId| {
            objs.is_none_or(|o| !o.is_empty() && o.iter().all(|o| s.possible_all(t).contains(o)))
        };
        while n != NONE {
            let node = &p.nodes[n as usize];
            match node.kind {
                SelectionKind::On(t) if covers(t) => {
                    self.children_through_on(node.first_child, objs, strict, out)?
                }
                // a selection planned once, printed as a fragment
                SelectionKind::Unit(root, _) | SelectionKind::Shared(root, _) => {
                    let first = p.nodes[root as usize].first_child;
                    self.children_through_on(first, objs, strict, out)?
                }
                // a fragment's body, planned once per subgraph
                SelectionKind::Spread(variant, _) if covers(p.variants[variant as usize].ty) => {
                    let root = p.variants[variant as usize].root;
                    self.children_through_on(p.nodes[root as usize].first_child, objs, strict, out)?
                }
                SelectionKind::Field(_) | SelectionKind::Added(_) => out.push(n),
                _ if strict => return None,
                _ => {}
            }
            n = node.next_sibling;
        }
        Some(())
    }

    /// A leaf field node: its key, schema name and arguments as written, and whether `sg`
    /// resolves it on `ty` itself (not through `@provides`). `None` for an object.
    pub(super) fn leaf(&self, n: u32, ty: TypeId, sg: u16) -> Option<Leaf<'a>> {
        let (p, s, op) = (self.p, self.s, self.op);
        let node = &p.nodes[n as usize];
        if node.first_child != NONE {
            return None;
        }
        let owns = |t: TypeId, name: u32| s.field(t, name).is_some_and(|f| s.owns(f, sg));
        // on an interface or union the objects decide: one with the field external (only
        // there through `@provides`) doesn't resolve it itself
        let owned = |name: u32| {
            ty != NONE
                && owns(ty, name)
                && (!s.is_abstract(ty)
                    || (s.possible_all(ty).iter()).all(|&t| !s.in_sg(t, sg) || owns(t, name)))
        };
        match node.kind {
            SelectionKind::Field(fid) => {
                let f = &op.fields[fid as usize];
                Some(Leaf {
                    key: op.keys.name(f.key),
                    name: f.name,
                    args: &op.src[f.args.0 as usize..f.args.1 as usize],
                    owned: owned(f.name),
                })
            }
            SelectionKind::Added(nm) => Some(Leaf {
                key: s.names.name(nm),
                name: nm,
                args: "",
                owned: owned(nm),
            }),
            _ => None,
        }
    }

    /// Walks a fetch's selection for the objects it fills, with their leaf fields
    pub(super) fn find_positions(
        &self,
        mut n: u32,
        ty: TypeId,
        on: TypeId,
        sg: u16,
        parent: u32,
        out: &mut Positions<'a>,
    ) {
        let (p, s, op) = (self.p, self.s, self.op);
        while n != NONE {
            let node = &p.nodes[n as usize];
            match node.kind {
                SelectionKind::On(t) => {
                    self.find_positions(node.first_child, t, t, sg, parent, out)
                }
                SelectionKind::Unit(root, _) | SelectionKind::Shared(root, _) => {
                    let first = p.nodes[root as usize].first_child;
                    self.find_positions(first, ty, on, sg, parent, out);
                }
                SelectionKind::Spread(variant, _) => {
                    let first = p.nodes[p.variants[variant as usize].root as usize].first_child;
                    self.find_positions(first, ty, on, sg, parent, out);
                }
                SelectionKind::Field(fid) if node.first_child != NONE && ty != NONE => {
                    let f = &op.fields[fid as usize];
                    if let Some(fd) = s.field(ty, f.name) {
                        let ret = s.fields[fd as usize].ret;
                        // objects without leaves never match: no need to skip them here
                        let at = out.at.len() as u32;
                        out.at.push(Position {
                            parent,
                            seg: (op.keys.name(f.key), on),
                            list: s.fields[fd as usize].flags >> LIST_SHIFT,
                            possible: s.possible_all(ret),
                            first: node.first_child,
                            ret,
                            sg,
                            leaves: None,
                        });
                        self.find_positions(node.first_child, ret, NONE, sg, at, out);
                    }
                }
                _ => {}
            }
            n = node.next_sibling;
        }
    }

    /// The store path and class of the objects at `segs` (response keys, type conditions)
    pub(super) fn path_of(&mut self, segs: &[(&str, TypeId)]) -> Option<(Path, u32)> {
        let mut steps = Vec::with_capacity(segs.len());
        let mut class = self.final_class(0);
        for &(key, on) in segs {
            let on = if on == NONE {
                NO_SET
            } else {
                self.type_set(on)
            };
            let keys = &self.classes_out[class as usize].keys;
            let field = Key::index_in(keys, key);
            if field == NO_FIELD {
                return None;
            }
            steps.push(Step { on, field });
            class = keys[field as usize].child;
            if class == NO_CLASS {
                return None;
            }
        }
        Some((steps.into(), class))
    }
}
