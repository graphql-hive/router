//! Entity reuse: which fetched entities an alias can copy instead of asking for them again.

use super::*;

/// What `children_through_on` does with a node that wraps fields in anything but a type
/// condition
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum OtherWrappers {
    Fail,
    LeaveOut,
}

/// An object position that passed the checks as a source, with where its keys came from
struct Found<'a> {
    source: Source,
    /// the fetch whose objects carry the representation's fields: the source's own, or for an
    /// own-path source the parent's (the keys came in the representations)
    key_fetch: u32,
    segs: Segs<'a>,
    /// `segs`' list depths, only when describing
    lists: Vec<u8>,
}

/// The cells of `keys` holding each wanted leaf, `None` when one is missing
fn copy_cells(keys: &[Key], wanted: &[Leaf]) -> Option<Box<[u16]>> {
    wanted
        .iter()
        .map(|w| Some(Key::cell_in(keys, w.key)).filter(|&c| c != NO_FIELD))
        .collect()
}

/// Whether `leaves` hold every key the representation reads (`__typename` is always known)
fn has_keys(leaves: &[Leaf], rep_keys: &[&str]) -> bool {
    rep_keys
        .iter()
        .all(|k| *k == "__typename" || leaves.iter().any(|l| l.key == *k && l.args.is_empty()))
}

/// What `reuse` found for one alias
pub(super) struct AliasReuse {
    pub(super) reuse: Box<Reuse>,
    /// The same in response terms, when the builder describes reuse
    pub(super) described: Option<DescribedReuse>,
}

impl<'a, 's, 'o> Builder<'a, 's, 'o> {
    /// Reuse unconditional leaf fields with one representation type, for the alias `at` asking
    /// for `fetches`. Adds both the provider of the data and the provider of its keys to
    /// `used`, the request has to wait for them.
    // the alias's parts as arguments, as `requests` has them
    #[allow(clippy::too_many_arguments)]
    pub(super) fn reuse(
        &mut self,
        at: FetchAt,
        fetches: &[u32],
        class: u32,
        reps: &[RepresentationTemplate],
        from: &[Source],
        used: &mut Vec<u32>,
    ) -> Option<AliasReuse> {
        let (p, s) = (self.p, self.s);
        // a @fromContext fetch asks with values from where it sits, copied ones could be wrong
        if reps.len() != 1
            || from.is_empty()
            || fetches
                .iter()
                .any(|&f| !p.fetches[f as usize].ctx.is_empty())
        {
            return None;
        }
        let wanted = self.wanted_leaves(fetches)?;
        let copy = copy_cells(&self.classes_out[class as usize].keys, &wanted)?;
        let fetch = &p.fetches[fetches[0] as usize];
        let rep = &fetch.reps[0];
        // what the representation reads: the key's fields, then each @requires' (nullable)
        let key = &s.ty(rep.ty).keys[rep.key as usize].sel;
        let required = rep
            .requiring_fields
            .iter()
            .map(|field| (&s.requires[&(*field, fetch.sg)], true));
        let selections: Vec<(&KeySel, bool)> =
            std::iter::once((key, false)).chain(required).collect();
        // leaves only
        let flat = |sel: &KeySel| {
            sel.on.is_empty()
                && sel
                    .fields
                    .iter()
                    .all(|(_, sub)| sub.fields.is_empty() && sub.on.is_empty())
        };
        if !selections.iter().all(|(sel, _)| flat(sel)) {
            return None;
        }
        let rep_keys: Vec<&str> = selections
            .iter()
            .flat_map(|(sel, _)| sel.fields.iter().map(|(n, _)| s.names.name(*n)))
            .collect();
        let found = self.matching_positions(from, &reps[0].types, &wanted, &rep_keys);
        // the representation's fields can also be read below a source's own types
        let mut with_subtypes = s.possible_all(rep.ty).to_vec();
        with_subtypes.push(rep.ty);
        let mut sources = Vec::new();
        let mut described_sources = Vec::new();
        for f in found {
            let Some(source) = self.reuse_source(&f, &wanted, &selections, &with_subtypes) else {
                continue;
            };
            for x in [f.source.fetch(), f.key_fetch] {
                if !used.contains(&x) {
                    used.push(x);
                }
            }
            sources.push(source);
            if self.describe {
                let steps = (f.segs.iter())
                    .zip(&f.lists)
                    .map(|(&(key, on), &list)| SourceStep {
                        response_key: key.into(),
                        on: (on != NONE).then(|| s.type_name(on).into()),
                        list_depth: list,
                    });
                described_sources.push(steps.collect());
            }
        }
        if sources.is_empty() {
            return None;
        }
        let described = self.describe.then(|| DescribedReuse {
            request: at.request,
            alias: at.alias,
            ty: s.type_name(rep.ty).into(),
            sources: described_sources,
            copy: wanted
                .iter()
                .map(|w| CopiedField {
                    response_key: w.key.into(),
                    field_name: s.names.name(w.name).into(),
                })
                .collect(),
        });
        Some(AliasReuse {
            reuse: Box::new(Reuse {
                copy,
                sources: sources.into(),
            }),
            described,
        })
    }

    /// The object positions of `from` that have every one of `types` and hold the `wanted`
    /// leaves, with where the representation's keys (`rep_keys`) can be read for them
    fn matching_positions(
        &mut self,
        from: &[Source],
        types: &[TypeId],
        wanted: &[Leaf<'a>],
        rep_keys: &[&str],
    ) -> Vec<Found<'a>> {
        let p = self.p;
        let mut found: Vec<Found<'a>> = Vec::new();
        for &source in from {
            self.positions_of(source);
            for i in 0..self.pos(source).at.len() {
                if !types
                    .iter()
                    .all(|t| self.pos(source).at[i].possible.contains(t))
                {
                    continue;
                }
                let leaves = self.leaves_at(source, i);
                let holds = wanted.iter().all(|w| {
                    leaves
                        .iter()
                        .any(|l| l.owned && l.key == w.key && l.name == w.name && l.args == w.args)
                });
                if !holds {
                    continue;
                }
                let key_fetch = if has_keys(leaves, rep_keys) {
                    source.fetch()
                } else if let Source::OwnPath(f) = source {
                    // the objects' keys came in the representations, from the parent fetch's
                    // objects at the same path
                    let Some(j) = self.parent_at(f) else { continue };
                    let parent = p.fetches[f as usize].parent;
                    if !has_keys(self.leaves_at(Source::Whole(parent), j), rep_keys) {
                        continue;
                    }
                    parent
                } else {
                    continue;
                };
                let pos = self.pos(source);
                found.push(Found {
                    source,
                    key_fetch,
                    segs: pos.path(i),
                    lists: if self.describe {
                        pos.lists(i)
                    } else {
                        Vec::new()
                    },
                });
            }
        }
        found
    }

    /// Where the store has the objects of `f`, and how to copy the `wanted` leaves and read
    /// the representation (`selections`) there. `None` when the store doesn't keep one of them.
    fn reuse_source(
        &mut self,
        f: &Found<'a>,
        wanted: &[Leaf<'a>],
        selections: &[(&KeySel, bool)],
        with_subtypes: &[TypeId],
    ) -> Option<ReuseSource> {
        let (path, c) = self.path_of(&f.segs)?;
        let copy = copy_cells(&self.classes_out[c as usize].keys, wanted)?;
        let typename = self.classes_out[c as usize].typename;
        // the representation's fields as found under the source: only the fields of `reps`
        // matter here, and the alias has a single one
        let mut src_fields = Vec::new();
        for &(sel, requires) in selections {
            self.rep_fields(sel, c, requires, &mut src_fields);
            if requires {
                self.rep_top_on(sel, with_subtypes, c, &mut src_fields);
            }
        }
        if src_fields
            .iter()
            .any(|f| f.field == NO_FIELD || !f.fallbacks.is_empty())
        {
            return None;
        }
        Some(ReuseSource {
            path,
            typename,
            reps: Box::new([src_fields.into()]),
            copy,
        })
    }

    /// The leaves the fetches ask for, by key (`__typename` aside). `None` when one asks for
    /// anything but plain fields, or for nothing.
    fn wanted_leaves(&self, fetches: &[u32]) -> Option<Vec<Leaf<'a>>> {
        let p = self.p;
        let mut wanted: Vec<Leaf<'a>> = Vec::new();
        let mut nodes = Vec::new();
        for &f in fetches {
            nodes.clear();
            let first = p.nodes[p.fetches[f as usize].root as usize].first_child;
            self.children_through_on(first, None, OtherWrappers::Fail, &mut nodes)?;
            for &n in &nodes {
                let leaf = self.leaf(n, NONE, 0)?;
                if leaf.key != "__typename" && !wanted.iter().any(|w| w.key == leaf.key) {
                    wanted.push(leaf);
                }
            }
        }
        (!wanted.is_empty()).then_some(wanted)
    }

    /// Index of `source` in `positions`: the fetches first, then the own-path ones
    fn slot(&self, source: Source) -> usize {
        match source {
            Source::Whole(f) => f as usize,
            Source::OwnPath(f) => self.p.fetches.len() + f as usize,
        }
    }

    /// The positions found for `source`, see `positions_of`
    pub(super) fn pos(&self, source: Source) -> &Positions<'a> {
        self.positions[self.slot(source)]
            .as_ref()
            .expect("positions_of ran for it")
    }

    /// Where the parent fetch's objects sit at entity fetch `f`'s own path, found once
    pub(super) fn parent_at(&mut self, f: u32) -> Option<usize> {
        let own = Source::OwnPath(f);
        if let Some(j) = self.pos(own).parent_at {
            return j.map(|j| j as usize);
        }
        let parent = Source::Whole(self.p.fetches[f as usize].parent);
        self.positions_of(parent);
        let (own_pos, par) = (self.pos(own), self.pos(parent));
        let j = (0..par.at.len()).find(|&j| Positions::same_path(own_pos, 0, par, j));
        let slot = self.slot(own);
        self.positions[slot]
            .as_mut()
            .expect("positions_of ran for it")
            .parent_at = Some(j.map(|j| j as u32));
        j
    }

    /// The leaf fields at position `i` of `source`, found once
    pub(super) fn leaves_at(&mut self, source: Source, i: usize) -> &[Leaf<'a>] {
        let slot = self.slot(source);
        // taken out while its leaves fill in, put back below
        let mut positions = self.positions[slot].take().unwrap();
        let at = &positions.at[i];
        let (start, end) = match at.leaves {
            Some(r) => r,
            None => {
                let (first, ret, sg, possible) = (at.first, at.ret, at.sg, at.possible);
                let mut nodes = Vec::new();
                let _ = self.children_through_on(
                    first,
                    Some(possible),
                    OtherWrappers::LeaveOut,
                    &mut nodes,
                );
                let start = positions.leaves.len() as u32;
                positions
                    .leaves
                    .extend(nodes.iter().filter_map(|&c| self.leaf(c, ret, sg)));
                let r = (start, positions.leaves.len() as u32);
                positions.at[i].leaves = Some(r);
                r
            }
        };
        let positions = self.positions[slot].insert(positions);
        &positions.leaves[start as usize..end as usize]
    }

    /// The object positions `source` fills, found once
    pub(super) fn positions_of(&mut self, source: Source) {
        let n = self.p.fetches.len();
        if self.positions.len() < 2 * n {
            self.positions.resize_with(2 * n, || None);
        }
        let slot = self.slot(source);
        if self.positions[slot].is_some() {
            return;
        }
        let p = self.p;
        let x = &p.fetches[source.fetch() as usize];
        let mut out = Positions::default();
        for (k, list, on) in p.paths.segments(x.path) {
            out.segs.push((p.key_name(k), on));
            out.seg_lists.push(list);
        }
        let first = p.nodes[x.root as usize].first_child;
        match source {
            // the objects at the fetch's own path only: its last step is the one position
            Source::OwnPath(_) => {
                if x.reps.len() == 1 && !out.segs.is_empty() {
                    let seg = out.segs.pop().expect("not empty");
                    let list = out.seg_lists.pop().expect("one per seg");
                    out.at.push(Position {
                        parent: NONE,
                        seg,
                        list,
                        possible: x.reps[0].types(),
                        first,
                        ret: x.reps[0].ty,
                        sg: x.sg,
                        leaves: None,
                    });
                }
            }
            Source::Whole(_) => {
                let ty = if x.parent == NONE { p.root_ty() } else { NONE };
                self.find_positions(first, ty, NONE, x.sg, NONE, &mut out);
            }
        }
        self.positions[slot] = Some(out);
    }

    /// The nodes from `n` on, with `... on T` wrappers and selections planned once opened.
    /// Anything else that wraps fields (conditions) is `other`'s to decide: it fails the walk
    /// with `None`, or it's left out (a source may hold less than it shows, never more). With `objs` (the objects the position
    /// can hold), a type condition that doesn't take all of them is left out too: its fields
    /// are there for some of the objects only, so they can't count for the position.
    pub(super) fn children_through_on(
        &self,
        mut n: u32,
        objs: Option<&[TypeId]>,
        other: OtherWrappers,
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
                    self.children_through_on(node.first_child, objs, other, out)?
                }
                // a selection planned once, printed as a fragment
                SelectionKind::Unit(root, _) | SelectionKind::Shared(root, _) => {
                    let first = p.nodes[root as usize].first_child;
                    self.children_through_on(first, objs, other, out)?
                }
                // a fragment's body, planned once per subgraph
                SelectionKind::Spread(variant, _) if covers(p.variants[variant as usize].ty) => {
                    let root = p.variants[variant as usize].root;
                    self.children_through_on(p.nodes[root as usize].first_child, objs, other, out)?
                }
                SelectionKind::Field(_) | SelectionKind::Added(_) => out.push(n),
                _ if other == OtherWrappers::Fail => return None,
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
            let on = self.type_filter(on);
            let keys = &self.classes_out[class as usize].keys;
            let field = Key::cell_in(keys, key);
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
