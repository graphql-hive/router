//! Escapes: parts a subgraph can't answer, planned once as units and placed in entity fetches elsewhere.

use super::*;

impl<'s, 'o> Planner<'s, 'o> {
    /// Children of `fid` that would be fetched by a key from inside it: when
    /// their subgraph owns `fid` too, fetch `fid` from there as well, next to
    /// this fetch rather than after it (one wave less). Only where that's
    /// next to: a query root field, or the root of an escaped field's unit
    /// (carried to the escape site keyless, see `unlifted`).
    #[cold]
    #[inline(never)]
    pub(super) fn split_off(
        &mut self,
        c: SelectionContext,
        fid: u32,
        fd: u32,
        range: (u32, u32),
    ) -> (u32, u32) {
        let s = self.s;
        let root = c.fetch != NONE && c.ty == s.query && !self.op.mutation;
        let unit_root = self.unit_root == fid && c.path == 0 && c.fetch == NONE;
        if !root && !unit_root {
            return range;
        }
        let range = if root {
            self.split_deep(c.sg, fid, fd, range)
        } else {
            range
        };
        let op = self.op;
        // where the child goes instead: a subgraph that owns it and `fid`
        let target = |e: &Escape| -> Option<SubgraphId> {
            // a chain (a deeper child lifted to here) too, at a root field
            let chained = root && e.field.chain_index().is_some();
            if e.rel != 0
                || e.is_list()
                || (e.field.written().is_none() && !chained)
                || e.keyless()
                || e.req
                || e.hop
                || e.query
                || e.defer != NONE
            {
                return None;
            }
            if root && e.ty != s.fields[fd as usize].ret {
                return None; // not to tell the root field's types apart, see `lift`
            }
            let fits = |g| g != c.sg && s.owns(fd, g) && !self.s.has_req(fd, g);
            if !e.multi || chained {
                return fits(e.sg).then_some(e.sg);
            }
            let x = s.field(e.ty, op.fields[e.field.field_id() as usize].name)?;
            s.owners(x).iter().copied().find(|&g| fits(g))
        };
        // at a unit's root the chain is keyed to its subgraph from the unit's
        // own one when the escape site can't (`keyed_after`): no key, no chain
        let keyed = |g: SubgraphId| !unit_root || self.key_for(c.ty, g, c.sg).is_some();
        let list = &self.escapes[range.0 as usize..range.1 as usize];
        if !list.iter().any(|e| target(e).is_some_and(keyed)) {
            return range;
        }
        // at a unit's root, something left below needs the later wave anyway:
        // the split would only add a request
        if unit_root && list.iter().any(|e| !target(e).is_some_and(keyed)) {
            return range;
        }
        let start = self.escapes.len() as u32;
        let at = s.object_or_none(c.ty);
        for i in range.0..range.1 {
            let e = self.escapes[i as usize];
            let Some(g) = target(&e).filter(|&g| !root || !self.joins_stay(range, &e, g, fd))
            else {
                self.escapes.push(e);
                continue;
            };
            self.keyless += 1;
            if root {
                // keyless here: `lift` takes it to the root field from its owner
                self.escapes.push(Escape {
                    key: NONE,
                    parked: NONE,
                    multi: false,
                    ..e
                });
                continue;
            }
            let ci = self.chains.add(fid, i, g);
            self.recording.push(Escape {
                conds: c.conds,
                at,
                root_obj: c.root_obj,
                ..Escape::new(c.ty, g, Item::chain(ci))
            });
        }
        (start, self.escapes.len() as u32)
    }

    /// Deeper down a query root field: an escape keyed from inside the field
    /// whose subgraph owns every field on the way up to the root field too
    /// is fetched with the root field from there instead (chains, one per
    /// level, see `chain_unit`), next to this fetch. The lists on the way
    /// are copied without it (they're shared).
    fn split_deep(&mut self, sg: SubgraphId, fid: u32, fd: u32, range: (u32, u32)) -> (u32, u32) {
        let s = self.s;
        if !self.others_own(sg, fd) {
            return range;
        }
        let mut tops = Vec::new();
        self.deep = self
            .deep_choose(sg, fid, fd, range)
            .map_or(DeepPass::Greedy, |pick| DeepPass::Picked(pick.into_iter()));
        let list = self.split_list(
            sg,
            s.fields[fd as usize].ret,
            range,
            &mut vec![(fid, s.query)],
            &mut tops,
        );
        if let DeepPass::Picked(left) = &self.deep {
            debug_assert_eq!(left.len(), 0, "fewer deep candidates than the dry pass met");
        }
        self.deep = DeepPass::Greedy;
        if tops.is_empty() {
            return range;
        }
        let (a, b) = list.unwrap_or(range);
        let start = self.escapes.len() as u32;
        for i in a..b {
            let e = self.escapes[i as usize];
            self.escapes.push(e);
        }
        // keyless here: `lift` takes each to the root field from its owner
        self.keyless += tops.len();
        for (_, k, g) in tops {
            let e = self.escapes[k as usize];
            self.escapes.push(Escape {
                sg: g,
                key: NONE,
                parked: NONE,
                multi: false,
                ..e
            });
        }
        (start, self.escapes.len() as u32)
    }

    /// Which deep escapes move to root requests, when something below the
    /// root field needs an entity fetch anyway: a greedy cover of the
    /// escapes by root requests (free where one is made already) and entity
    /// requests, so ones local in an owner can share an entity request
    /// instead of each opening a root request. None: move what can move.
    #[cold]
    #[inline(never)]
    fn deep_choose(
        &mut self,
        sg: SubgraphId,
        fid: u32,
        fd: u32,
        range: (u32, u32),
    ) -> Option<Vec<Option<SubgraphId>>> {
        let s = self.s;
        self.deep = DeepPass::Dry {
            cands: Vec::new(),
            entity_below: false,
        };
        self.split_list(
            sg,
            s.fields[fd as usize].ret,
            range,
            &mut vec![(fid, s.query)],
            &mut Vec::new(),
        );
        let DeepPass::Dry {
            cands,
            entity_below,
        } = std::mem::take(&mut self.deep)
        else {
            return None; // split_list keeps the pass it's given, units never get here
        };
        let stays = entity_below || cands.iter().any(|c| c.roots.is_empty());
        if !stays
            || !cands
                .iter()
                .any(|c| !c.roots.is_empty() && !c.entity.is_empty())
        {
            return None;
        }
        let free: Vec<SubgraphId> = cands
            .iter()
            .flat_map(|c| c.roots.iter().copied())
            .filter(|g| self.root_memo.contains_key(g))
            .collect();
        Some(deep_cover(&cands, &free))
    }

    /// Right below a root field: escape `e` (several owners) would move to
    /// a new root request from `g`, but a sibling that stays goes to one of
    /// its owners anyway. It joins that fetch instead, a request less.
    fn joins_stay(&self, (a, b): (u32, u32), e: &Escape, g: SubgraphId, rf: u32) -> bool {
        let s = self.s;
        if !e.multi || e.field.written().is_none() || self.root_memo.contains_key(&g) {
            return false;
        }
        let Some(f) = s.field(e.ty, self.op.fields[e.field.field_id() as usize].name) else {
            return false;
        };
        let owners = s.owners(f);
        self.escapes[a as usize..b as usize].iter().any(|x| {
            x.rel == 0
                && x.field.written().is_some()
                && !x.keyless()
                && !x.multi
                && !x.req
                && x.ty == e.ty
                && owners.contains(&x.sg)
                && !s.owns(rf, x.sg)
        })
    }

    /// Does a subgraph other than `sg` own root field `fd` (no @requires)?
    fn others_own(&self, sg: SubgraphId, fd: u32) -> bool {
        let s = self.s;
        let mut owners = s.owners(fd).iter();
        owners.any(|&g| g != sg && !self.s.has_req(fd, g))
    }

    /// `split_deep` for one list on `ty` planned in `sg`, `up`: the fields
    /// above it (field, type it's on), from the root field down. New range
    /// when something moved; what moved in `tops`: (root field, escape right
    /// below it, subgraph).
    fn split_list(
        &mut self,
        sg: SubgraphId,
        ty: TypeId,
        (a, b): (u32, u32),
        up: &mut Vec<(u32, TypeId)>,
        tops: &mut Vec<(u32, u32, SubgraphId)>,
    ) -> Option<(u32, u32)> {
        if self.step_out_of_time() {
            return None;
        }
        let s = self.s;
        let mut out: Vec<Escape> = Vec::with_capacity((b - a) as usize);
        let mut changed = false;
        for i in a..b {
            let e = self.escapes[i as usize];
            // a fragment spread right here: its escapes are at this level too
            if e.is_list()
                && e.list_field() == NONE
                && e.rel == 0
                && e.conds == NONE
                && e.on == NONE
                && e.ty == ty
                && !up.is_empty()
            {
                if let Some(r) = self.split_list(sg, ty, e.range, up, tops) {
                    changed = true;
                    out.push(Escape { range: r, ..e });
                    continue;
                }
                out.push(e);
                continue;
            }
            // a list below a written field of this type, not narrowed
            if e.is_list() {
                let f = e.list_field();
                let below = f != NONE
                    && e.conds == NONE
                    && e.on == NONE
                    && s.field(ty, self.op.fields[f as usize].name)
                        .is_some_and(|x| s.fields[x as usize].ret == e.ty);
                if below {
                    up.push((f, ty));
                    let r = self.split_list(sg, e.ty, e.range, up, tops);
                    up.pop();
                    if let Some(r) = r {
                        changed = true;
                        out.push(Escape { range: r, ..e });
                        continue;
                    }
                }
                out.push(e);
                continue;
            }
            if up.is_empty()
                || e.rel != 0
                || e.field.written().is_none()
                || e.keyless()
                || e.req
                || e.hop
                || e.query
                || e.defer != NONE
                || e.ty != ty
            {
                // an entity fetch below the root fetch all the same
                if let DeepPass::Dry { entity_below, .. } = &mut self.deep {
                    *entity_below |= !e.keyless() && !e.query && e.defer == NONE;
                }
                out.push(e);
                continue;
            }
            let Some(lf) = s.field(ty, self.op.fields[e.field.field_id() as usize].name) else {
                out.push(e);
                continue;
            };
            let free = |g: SubgraphId, f: u32| s.owns(f, g) && !self.s.has_req(f, g);
            let path_owned = |g: SubgraphId| {
                g != sg
                    && up.iter().all(|&(f, t)| {
                        s.field(t, self.op.fields[f as usize].name)
                            .is_some_and(|x| free(g, x))
                    })
            };
            // an owner with a root request already (or one moved to here) first
            let used =
                |g: SubgraphId| self.root_memo.contains_key(&g) || tops.iter().any(|t| t.2 == g);
            if matches!(self.deep, DeepPass::Dry { .. }) {
                let roots: Vec<SubgraphId> = if e.multi {
                    s.owners(lf)
                        .iter()
                        .copied()
                        .filter(|&g| path_owned(g))
                        .collect()
                } else {
                    Some(e.sg).filter(|&g| path_owned(g)).into_iter().collect()
                };
                let owners: Vec<SubgraphId> = if e.multi {
                    s.owners(lf).to_vec()
                } else {
                    vec![e.sg]
                };
                let entity: Vec<SubgraphId> = owners
                    .into_iter()
                    .filter(|&h| {
                        h != sg
                            && (self.op.fields[e.field.field_id() as usize].set == NONE || {
                                let (r, n) = self.quiet_unit(e.field, h, e.ty);
                                n == 0 && r.0 == r.1
                            })
                    })
                    .collect();
                if let DeepPass::Dry { cands, .. } = &mut self.deep {
                    cands.push(DeepCand { roots, entity });
                }
                out.push(e);
                continue;
            }
            let g = if let DeepPass::Picked(pick) = &mut self.deep {
                let decision = pick.next();
                debug_assert!(
                    decision.is_some(),
                    "more deep candidates than the dry pass met"
                );
                decision.flatten()
            } else if e.multi {
                s.owners(lf)
                    .iter()
                    .copied()
                    .filter(|&g| path_owned(g))
                    .max_by_key(|&g| (used(g), std::cmp::Reverse(g)))
            } else {
                Some(e.sg).filter(|&g| path_owned(g))
            };
            let Some(g) = g.filter(|&g| {
                up.len() > 1
                    || !s
                        .field(s.query, self.op.fields[up[0].0 as usize].name)
                        .is_some_and(|rf| self.joins_stay((a, b), &e, g, rf))
            }) else {
                out.push(e);
                continue;
            };
            // chains from the deepest level up: each is its field with only
            // the one below it
            let mut k = i;
            for &(f, t) in up[1..].iter().rev() {
                let ci = self.chains.add(f, k, g);
                self.escapes.push(Escape {
                    at: s.object_or_none(t),
                    ..Escape::new(t, g, Item::chain(ci))
                });
                k = self.escapes.len() as u32 - 1;
            }
            tops.push((up[0].0, k, g));
            changed = true;
        }
        if !changed {
            return None;
        }
        let start = self.escapes.len() as u32;
        self.escapes.extend(out);
        Some((start, self.escapes.len() as u32))
    }

    /// Field `fd` on object type `o` lives in another subgraph.
    pub(super) fn escape(&mut self, c: SelectionContext, fid: u32, o: TypeId, fd: u32) {
        let s = self.s;
        let name = s.fields[fd as usize].name;
        // resolved only by an interface object: fetched as that interface
        let (et, fd) = if s.owners(fd).is_empty() {
            self.via_iobj(o, name).unwrap_or((o, fd))
        } else {
            (o, fd)
        };
        // through an interface object: only its subgraphs, a subgraph with
        // the real interface would split it back onto `o` and come back here
        let iobj_owners: Vec<SubgraphId>;
        let owners = if et == o {
            s.owners(fd)
        } else {
            iobj_owners = s
                .owners(fd)
                .iter()
                .copied()
                .filter(|&g| s.is_iobj(et, g))
                .collect();
            &iobj_owners[..]
        };
        if owners.is_empty() {
            self.record_issue(IssueKind::NoOwner, o, name);
            return;
        }
        // owned here but has @requires: back into this subgraph through _entities
        // (or another owner when this subgraph can't key itself)
        let back = if owners.contains(&c.sg) {
            self.key_here(c, et, c.sg).map(|k| (c.sg, k))
        } else {
            None
        };
        // a leaf another owner has with nothing required: one call instead of two
        let back = match back {
            Some((g, _)) if self.op.fields[fid as usize].set == NONE && self.s.has_req(fd, g) => {
                owners
                    .iter()
                    .filter(|&&h| h != g && !self.s.has_req(fd, h))
                    .find_map(|&h| self.key_here(c, et, h).map(|k| (h, k)))
                    .or(back)
            }
            _ => back,
        };
        let picked = back.or_else(|| {
            owners
                .iter()
                .filter(|&&g| g != c.sg)
                .find_map(|&g| self.key_here(c, et, g).map(|k| (g, k)))
        });
        // no key with fields here: one whose fields other subgraphs can give
        let hop = if picked.is_none() {
            self.hop_key(et, if s.is_object(o) { o } else { et }, owners, c.sg)
        } else {
            None
        };
        if let Some((g, key)) = hop {
            // with @requires there: the required fields come first too
            let req = self.s.has_req(fd, g);
            if req {
                self.check_required(o, fd, g, c.sg);
            }
            let keys = PendingKeySelection {
                node: c.node,
                node_ty: self.keyed_on(c, et, key, req.then_some((fd, g))),
                o,
                key_type: et,
                key,
                req: if req { fd } else { NONE },
                target: g,
                from: c.sg,
                prov: c.prov,
                hop: true,
                dirs: self.op.fields[fid as usize].dirs,
            };
            let at = s.object_or_none(o);
            let e = Escape {
                rel: c.path,
                conds: c.conds,
                key,
                parked: self.keys_for_escape(keys, c.fetch == NONE),
                req,
                hop: true,
                at,
                root_obj: if c.path == 0 { NONE } else { c.root_obj },
                defer: c.defer,
                ..Escape::new(et, g, Item::field(fid))
            };
            return self.escape_at(c, e);
        }
        let Some((g, key)) = picked else {
            // a field of the query type below the root: the owner's own root. Under root
            // fields only (no fetch yet), it goes with the parent field from its owner instead,
            // next to the others and not a wave later
            // (never under a mutation: that would run it again elsewhere)
            let by_parent = c.fetch == NONE
                && !self.op.mutation
                && !self.op.subscription
                && !self.s.has_req(fd, owners[0]);
            if o == s.query && !by_parent {
                let e = Escape {
                    rel: c.path,
                    conds: c.conds,
                    root_obj: c.root_obj,
                    defer: c.defer,
                    ..Escape::root_query(o, owners[0], Item::field(fid))
                };
                return self.escape_at(c, e);
            }
            // no key to get there from here: maybe through the parent field
            if c.fetch == NONE && !self.s.has_req(fd, owners[0]) {
                let at = s.object_or_none(o);
                self.keyless += 1;
                self.recording.push(Escape {
                    rel: c.path,
                    conds: c.conds,
                    at,
                    root_obj: c.root_obj,
                    ..Escape::new(et, owners[0], Item::field(fid))
                });
            } else {
                self.record_issue(IssueKind::NoUsableKey, o, name);
            }
            return;
        };
        let req = self.s.has_req(fd, g);
        if req {
            self.check_required(o, fd, g, c.sg);
        }
        let req_fd = if req { fd } else { NONE };
        let keys = PendingKeySelection {
            node: c.node,
            node_ty: self.keyed_on(c, et, key, req.then_some((fd, g))),
            o,
            key_type: et,
            key,
            req: req_fd,
            target: g,
            from: c.sg,
            prov: c.prov,
            hop: false,
            dirs: self.op.fields[fid as usize].dirs,
        };
        // in a `... @defer` fragment it's leaving this fetch anyway: no owner is preferred
        let multi = !req
            && owners.len() > 1
            && (c.defer != NONE || !owners.contains(&c.sg))
            && owners.iter().all(|&h| !self.s.has_req(fd, h));
        let at = s.object_or_none(o);
        let e = Escape {
            rel: c.path,
            conds: c.conds,
            key,
            parked: self.keys_for_escape(keys, c.fetch == NONE || multi),
            req,
            at,
            root_obj: if c.path == 0 { NONE } else { c.root_obj },
            multi,
            defer: c.defer,
            ..Escape::new(et, g, Item::field(fid))
        };
        self.escape_at(c, e);
    }

    /// A resolvable key of `o` in one of `owners` whose fields `from` has or
    /// can get from a subgraph it can key.
    /// `kt`: the type whose keys are used (an interface object's interface),
    /// `o`: the type their fields are fetched on (the object at the position).
    pub(super) fn hop_key(
        &self,
        kt: TypeId,
        o: TypeId,
        owners: &[SubgraphId],
        from: SubgraphId,
    ) -> Option<(SubgraphId, u32)> {
        let mut seen = owners.to_vec();
        self.hop_key_in(kt, o, owners, from, NONE, &mut seen)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn hop_key_in(
        &self,
        kt: TypeId,
        o: TypeId,
        owners: &[SubgraphId],
        from: SubgraphId,
        not: u32,
        seen: &mut Vec<SubgraphId>,
    ) -> Option<(SubgraphId, u32)> {
        let s = self.s;
        owners.iter().find_map(|&g| {
            let keys = &s.ty(kt).keys;
            let i = keys.iter().position(|k| {
                k.sg == g
                    && k.resolvable
                    && k.sel.plain()
                    && k.sel.fields.iter().all(|(n, _)| *n != not)
                    && k.sel.fields.iter().all(|(n, sub)| {
                        let Some(f) = s.field(o, *n) else {
                            return false;
                        };
                        let h = match self.provider_in(o, *n, sub, from, seen) {
                            Ok(None) => from,
                            Ok(Some((h, _))) if !self.s.has_req(f, h) => h,
                            _ => return false,
                        };
                        sub.fields.is_empty() || self.reachable(s.fields[f as usize].ret, sub, h)
                    })
            })?;
            Some((g, i as u32))
        })
    }

    /// An interface object `o` implements whose field `name` some subgraph
    /// resolves, with that field.
    pub(super) fn via_iobj(&self, o: TypeId, name: u32) -> Option<(TypeId, u32)> {
        let s = self.s;
        s.iobjs.iter().find_map(|&i| {
            let f = s
                .field(i, name)
                .filter(|_| has_type(&s.ty(i).possible, o))?;
            (!s.owners(f).is_empty()).then_some((i, f))
        })
    }

    /// Something at an interface object position that needs the real object
    /// type (`__typename`, a condition on another type): fetched as an entity
    /// of the interface from a subgraph that knows its objects.
    pub(super) fn fetch_real(&mut self, c: SelectionContext, unit: Item) {
        let s = self.s;
        let i = c.ty;
        // the one most of the fields next to it go to anyway, so it's no fetch of its own
        let siblings = |g: SubgraphId| {
            if self.cur_set == NONE {
                return 0;
            }
            let op = self.op;
            op.set(self.cur_set)
                .iter()
                .filter(|sel| match **sel {
                    Sel::Field(f) => s
                        .field(i, op.fields[f as usize].name)
                        .is_some_and(|fd| s.owns(fd, g)),
                    _ => false,
                })
                .count()
        };
        // the fragment's own fields first: the one that has them answers it in one go
        let op = self.op;
        let fragment = match unit.kind() {
            ItemKind::Inline(iid) => {
                let inl = &op.inlines[iid as usize];
                inl.cond
                    .and_then(|t| s.type_by_name(op.text(t)))
                    .map(|t| (t, inl.set))
            }
            ItemKind::Spread(sid) => {
                let fr = &op.frags[op.spreads[sid as usize].frag as usize];
                s.type_by_name(op.text(fr.cond)).map(|t| (t, fr.set))
            }
            _ => None,
        };
        let own = |g: SubgraphId| {
            let Some((t, set)) = fragment else {
                return 0;
            };
            op.set(set)
                .iter()
                .filter(|sel| match **sel {
                    Sel::Field(f) => s
                        .field(t, op.fields[f as usize].name)
                        .is_some_and(|fd| s.owns(fd, g)),
                    _ => false,
                })
                .count()
        };
        let mut real: Option<(SubgraphId, u32)> = None;
        let mut best = 0;
        for &g in s.ty(i).sgs.iter().filter(|&&g| !s.is_iobj(i, g)) {
            let Some(k) = self.key_for(i, g, c.sg) else {
                continue;
            };
            let n = own(g) * 1024 + siblings(g);
            if real.is_none() || n > best {
                real = Some((g, k));
                best = n;
            }
        }
        let Some((g, key)) = real else {
            self.record_issue(IssueKind::UnresolvableInterfaceObject, i, NONE);
            return;
        };
        let keys = PendingKeySelection {
            node: c.node,
            node_ty: i,
            o: i,
            key_type: i,
            key,
            req: NONE,
            target: g,
            from: c.sg,
            prov: NONE,
            hop: false,
            dirs: (0, 0),
        };
        let root_obj = if c.path == 0 { NONE } else { c.root_obj };
        let e = Escape {
            rel: c.path,
            conds: c.conds,
            key,
            parked: self.keys_for_escape(keys, c.fetch == NONE),
            root_obj,
            ..Escape::new(i, g, unit)
        };
        self.escape_at(c, e);
    }

    /// Widens what object types the unit at `node` is asked for by an escape sitting on
    /// `at` (NONE: an abstract position, all of them). Only narrowed units get an entry: one
    /// placed here before without an entry was asked for on all types.
    #[inline]
    pub(super) fn note_unit_objs(&mut self, node: u32, unit: u32, at: TypeId) {
        if let Some(objs) = self.plan.unit_objs.get_mut(&(node, unit)) {
            if at == NONE {
                objs.clear();
            } else if !objs.is_empty() && !objs.contains(&at) {
                objs.push(at);
            }
            return;
        }
        if at == NONE {
            return;
        }
        let before = self.at_node.has_unit(node, unit);
        self.plan
            .unit_objs
            .insert((node, unit), if before { Vec::new() } else { vec![at] });
    }

    /// Records the escape (inside a fragment) or plans it now (in a fetch).
    pub(super) fn escape_at(&mut self, c: SelectionContext, e: Escape) {
        if c.fetch == NONE {
            self.plan.stats.recorded += 1;
            self.recording.push(e);
            return;
        }
        if e.multi {
            self.multi_q.push((c, e));
            return;
        }
        self.plan.stats.replays += 1;
        let at = if e.req && !self.s.ctx_args.is_empty() {
            self.ctx_here(c, &e)
        } else {
            NONE
        };
        let here = at != NONE;
        // a deferred field the part it's in fetches already, at the same place
        if !here
            && e.defer != NONE
            && !e.query
            && (self.fetched_apart(c, &e) || self.defer_in_primary(c, &e))
        {
            return;
        }
        let ef = if here {
            c.fetch
        } else if e.defer != NONE && !e.query {
            self.defer_fetch(c, &e)
        } else if e.query {
            self.query_fetch(e.sg, e.rel, c.fetch)
        } else if e.req {
            self.requires_fetch(c, &e)
        } else if e.hop {
            self.hop_fetch(c, &e)
        } else {
            self.entity_fetch(e.sg, e.rel, c.fetch, false)
        };
        if !self.plan.stats.second_pass {
            self.replays.note_placed(ef, c, e);
        }
        if self.cur_unit != NONE && ef != c.fetch {
            self.branches.from_unit.push((ef, c.fetch, self.cur_unit));
        }
        if self.defer && ef != c.fetch {
            self.note_inputs(ef, c, &e);
        }
        if !e.req && !e.hop && !e.query {
            self.add_rep(ef, e.ty, e.key, NONE, e.at);
        }
        if !self.s.ctx_args.is_empty() && !here {
            self.chain_ctx(c, &e, ef);
        }
        let root = self.plan.fetches[ef as usize].root;
        let mut node = match () {
            _ if here && self.path_ty_is(e.rel, c, e.ty) => at,
            _ if here => self.get_or_append_child(at, SelectionKind::On(e.ty)),
            _ if e.query => root,
            _ => self.get_or_append_child(root, SelectionKind::On(e.ty)),
        };
        // fields under `@include`/`@skip` merge with the ones next to them: clashes are
        // looked for at this level, not in the condition's node
        let level = node;
        let guards = if here {
            Vec::new()
        } else {
            self.cond_list(e.conds)
        };
        for guard in guards {
            node = self.find_cond(node, guard);
        }
        // The escaped field is planned once per (field, subgraph, type) like a
        // fragment; here we only point at it and replay its own escapes.
        let mut piece = self.escape_unit(e.field, e.sg, e.ty);
        if here && self.defer_walk.wrote_in_piece {
            piece = self.without_loop(node, piece, |me| me.escape_unit(e.field, e.sg, e.ty));
        }
        let (unit, (a, b)) = piece;
        if (e.at != NONE || !self.plan.unit_objs.is_empty()) && self.s.is_abstract(e.ty) {
            self.note_unit_objs(node, unit, e.at);
        }
        if here || e.req || e.hop || e.query || e.defer != NONE {
            set_bit(&mut self.branches.unsplit, ef);
        } else {
            let key = match e.field.written() {
                Some(f) => self.op.fields[f as usize].key,
                // any other item stands for itself
                None => e.field.encoded(),
            };
            self.branches.units.push(UnitAt {
                fetch: ef,
                path: e.rel,
                key,
                unit,
                ty: e.ty,
                conds: e.conds,
            });
        }
        if !self.stashed.is_empty() {
            if let Some(sp) = self.stashed.remove(&unit) {
                self.plan.spots.extend(sp);
            }
        }
        if self.keyless > 0 {
            self.unlifted(c, &e, a, b, ef, node);
        }
        let ec = SelectionContext::new(e.sg, ef, node, e.ty, e.rel);
        if let Some(at) = self.at_node.add_unit(node, unit, e.rel) {
            // already here, escapes already replayed, for this path or for one under another
            // type condition: then the fetches below only take that branch's entities
            let first = *at;
            if first & Replays::SPAN != 0 {
                if first != NONE {
                    let from = self.replays.spans[(first & !Replays::SPAN) as usize].path;
                    let covered = from == e.rel
                        || self.plan.fetches[ef as usize].defer == NONE
                            && self.plan.paths.covers(self.s, from, e.rel);
                    self.unit_again(ec, unit, (a, b), &e, first, covered);
                }
            } else if first != e.rel && self.plan.fetches[ef as usize].defer != NONE {
                // once more, and they take every branch's (`widen`)
                *at = NONE;
                self.replay_one(ec, (a, b), e.rel, e.conds, (e.ty, e.ty), NONE);
            }
            return;
        }
        let key = match e.field.kind() {
            ItemKind::Field(f) => self.op.fields[f as usize].key,
            ItemKind::Chain(ci) => self.op.fields[self.chains.get(ci).0 as usize].key,
            _ => NONE,
        };
        match if key == NONE {
            None
        } else {
            self.unit_keys.get(&(level, key)).copied()
        } {
            Some(other) if other != unit && self.units_clash(other, unit) => {
                let plain = self.plan.paths.plain[self.plan.fetches[ef as usize].path as usize];
                if self.clash.typed_exact.contains(&plain) {
                    // same type conditions, still can't merge: would need aliases
                    let field = match e.field.chain_index() {
                        Some(ci) => self.chains.get(ci).0,
                        None => e.field.field_id(),
                    };
                    let name = self.op.fields[field as usize].name;
                    self.record_issue(IssueKind::UnmergeableFields, e.ty, name);
                }
                self.clash.record(plain, &self.plan.paths);
            }
            Some(_) => {}
            None if key != NONE => {
                self.unit_keys.insert((level, key), unit);
            }
            None => {}
        }
        // only a deferred part puts a second entity fetch at the same place
        if self.defer && !here && key != NONE {
            self.clash_across(ef, e.ty, key, unit);
        }
        self.append_node(node, SelectionKind::Unit(unit, e.ty));
        let prev = std::mem::replace(&mut self.cur_unit, unit);
        // escapes below keep the conditions this one is under
        self.replay_unit(ec, unit, (a, b), &e);
        self.cur_unit = prev;
    }

    /// A parent field fetched again for a lifted child (a chain) can have @fromContext
    /// arguments in that subgraph: their values come along like for the field itself.
    #[cold]
    #[inline(never)]
    fn chain_ctx(&mut self, c: SelectionContext, e: &Escape, ef: u32) {
        let Some(ci) = e.field.chain_index() else {
            return;
        };
        let name = self.op.fields[self.chains.get(ci).0 as usize].name;
        let Some(fd) = self.s.field(e.ty, name) else {
            return;
        };
        if self.reads_ctx(fd, e.sg) {
            self.ctx_link_at(c.fetch, e.rel, e.sg, e.ty, fd, ef);
        }
    }

    /// Escapes right under field `fid` with no key from here: fetched with
    /// the field from a subgraph that can key the parent (`c`), or with the
    /// whole root field from its owner. Else lifted again, one level up.
    #[cold]
    #[inline(never)]
    pub(super) fn lift(&mut self, c: SelectionContext, fid: u32, fd: u32, range: (u32, u32)) {
        let s = self.s;
        let mut found = Vec::new();
        self.keyless_conds(range, NONE, &mut found);
        for k in found {
            let child = self.escapes[k as usize];
            let cands: Vec<SubgraphId> = if child.field.chain_index().is_some() {
                vec![child.sg]
            } else {
                let cf = s
                    .field(
                        child.ty,
                        self.op.fields[child.field.field_id() as usize].name,
                    )
                    .unwrap();
                s.owners(cf).to_vec()
            };
            let owned: Vec<SubgraphId> = cands.iter().copied().filter(|&g| s.owns(fd, g)).collect();
            let root = c.ty == s.query || c.ty == s.mutation || c.ty == s.subscription;
            if root && c.fetch != NONE && !self.op.mutation && !self.op.subscription {
                // the same root field from another subgraph, but only for
                // another field of the object: not to tell its types apart
                let split = child.ty != s.fields[fd as usize].ret;
                match owned.first().filter(|_| !split) {
                    Some(&g) => self.root_chain(c, fid, k, g),
                    None if self.reenter(c, fid, fd, child) => {}
                    None => self.record_issue(IssueKind::NoUsableKey, child.ty, NONE),
                }
                continue;
            }
            // at the root of an escaped field's unit: carried to the escape
            // site, keyed from there next to this fetch (see `unlifted`)
            let unit_root =
                self.unit_root == fid && c.path == 0 && c.fetch == NONE && !owned.is_empty();
            let picked = if unit_root {
                None
            } else {
                owned
                    .iter()
                    .find_map(|&g| self.key_for(c.ty, g, c.sg).map(|key| (g, key)))
            };
            // nobody owns both: a field of the query type goes back to the root right there
            if owned.is_empty() && self.reenter(c, fid, fd, child) {
                continue;
            }
            // nobody owns both: carried up all the same, reported at the top
            let g0 = owned.first().copied().unwrap_or(NOBODY);
            // abstract with no key: each object by its own key
            if picked.is_none()
                && !unit_root
                && !s.is_object(c.ty)
                && c.fetch == NONE
                && self.lift_split(c, fid, k, &cands)
            {
                continue;
            }
            let ci = self.chains.add(fid, k, picked.map_or(g0, |p| p.0));
            let at = s.object_or_none(c.ty);
            let mut e = Escape {
                rel: c.path,
                conds: c.conds,
                at,
                root_obj: if c.path == 0 { NONE } else { c.root_obj },
                ..Escape::new(c.ty, g0, Item::chain(ci))
            };
            let Some((g, key)) = picked else {
                if c.fetch == NONE {
                    self.keyless += 1;
                    self.recording.push(e);
                } else {
                    self.record_issue(IssueKind::NoUsableKey, child.ty, NONE);
                }
                continue;
            };
            e.sg = g;
            e.key = key;
            let keys = PendingKeySelection {
                node: c.node,
                node_ty: self.keyed_on(c, c.ty, key, None),
                o: c.ty,
                key_type: c.ty,
                key,
                req: NONE,
                target: g,
                from: c.sg,
                prov: NONE,
                hop: false,
                dirs: (0, 0),
            };
            e.parked = self.keys_for_escape(keys, c.fetch == NONE);
            self.escape_at(c, e);
        }
    }

    /// A field of the query type that couldn't go with its parent field (`escape`): a root
    /// query of its owner merged in where it is, below field `fid`. False for any other
    /// escape.
    #[cold]
    fn reenter(&mut self, c: SelectionContext, fid: u32, fd: u32, child: Escape) -> bool {
        let q = self.s.query;
        if child.ty != q || child.field.chain_index().is_some() || child.query || child.rel != 0 {
            return false;
        }
        let (rel, _) = self.child_pos(c, fid, fd);
        // under the parent field's conditions too, like any escape replayed here
        let conds = self.chain_onto(child.conds, c.conds);
        let e = Escape {
            rel,
            conds,
            root_obj: c.root_obj,
            defer: child.defer,
            ..Escape::root_query(q, child.sg, child.field)
        };
        self.escape_at(c, e);
        true
    }

    /// `lift` at an abstract position: the parent field from an owner of
    /// both, per object that can show up here. False when some object
    /// can't (nothing recorded then).
    fn lift_split(&mut self, c: SelectionContext, fid: u32, k: u32, cands: &[SubgraphId]) -> bool {
        let s = self.s;
        let name = self.op.fields[fid as usize].name;
        let (a, b) = self.possible_in(c.ty, c.sg);
        let mut picks = Vec::new();
        for &o in &self.possible_pool[a as usize..b as usize] {
            let Some(of) = s.field(o, name) else {
                return false;
            };
            let Some((g, key)) = cands
                .iter()
                .filter(|&&g| s.owns(of, g))
                .find_map(|&g| self.key_for(o, g, c.sg).map(|key| (g, key)))
            else {
                return false;
            };
            picks.push((o, g, key));
        }
        if picks.is_empty() {
            return false;
        }
        for (o, g, key) in picks {
            let ci = self.chains.add(fid, k, g);
            let keys = PendingKeySelection {
                node: c.node,
                node_ty: self.keyed_on(c, o, key, None),
                o,
                key_type: o,
                key,
                req: NONE,
                target: g,
                from: c.sg,
                prov: NONE,
                hop: false,
                dirs: (0, 0),
            };
            let e = Escape {
                rel: c.path,
                conds: c.conds,
                key,
                parked: self.keys_for_escape(keys, true),
                at: o,
                root_obj: if c.path == 0 { NONE } else { c.root_obj },
                ..Escape::new(o, g, Item::chain(ci))
            };
            self.recording.push(e);
        }
        true
    }

    /// The keys an escape needs at its position. They go in once the selection there is walked,
    /// so written key fields win: the one being walked, or with `park` (in a fragment, or no
    /// owner picked yet) whichever the escape ends up planned in. Gives `Escape::parked`.
    fn keys_for_escape(&mut self, keys: PendingKeySelection, park: bool) -> u32 {
        if park {
            self.parked_keys.push(keys);
            self.parked_keys.len() as u32 - 1
        } else {
            self.pending_keys.push(keys);
            NONE
        }
    }

    /// `keyless_in` for planning them: one inside a fragment spread under
    /// @skip/@include comes back as a copy with those conditions on top of its
    /// own, so whatever fetches it is under them too.
    fn keyless_conds(&mut self, (a, b): (u32, u32), conds: u32, out: &mut Vec<u32>) {
        if self.step_out_of_time() {
            return;
        }
        for i in a..b {
            let e = self.escapes[i as usize];
            let list = e.is_list();
            if e.rel != 0 || !list && !e.keyless() {
                continue;
            }
            if !list && conds == NONE {
                out.push(i);
                continue;
            }
            if list && (e.conds == NONE || conds == NONE) {
                let inner = if conds == NONE { e.conds } else { conds };
                self.keyless_conds(e.range, inner, out);
                continue;
            }
            // memo by (escape, conditions above): the same copy every time, so
            // chains and units of it are shared too
            let at = match self.cond_copies.get(&(i, conds)) {
                Some(&at) => at,
                None => {
                    let at = self.under_conds(e, conds);
                    self.cond_copies.insert((i, conds), at);
                    at
                }
            };
            if list {
                self.keyless_conds(e.range, at, out);
            } else {
                out.push(at);
            }
        }
    }

    /// A list's conditions under `conds`, or a copy of escape `e` under them.
    fn under_conds(&mut self, e: Escape, conds: u32) -> u32 {
        let merged = self.chain_onto(e.conds, conds);
        if e.is_list() {
            return merged;
        }
        self.escapes.push(Escape { conds: merged, ..e });
        self.escapes.len() as u32 - 1
    }

    /// Keyless escapes right at the root of an escape list.
    pub(super) fn keyless_in(&mut self, (a, b): (u32, u32), out: &mut Vec<u32>) {
        if self.step_out_of_time() {
            return;
        }
        for i in a..b {
            let e = self.escapes[i as usize];
            if e.rel != 0 {
                continue;
            }
            if e.is_list() {
                self.keyless_in(e.range, out);
            } else if e.keyless() {
                out.push(i);
            }
        }
    }

    /// Keyless escapes at the root of escaped field `e`'s unit: fetched
    /// with `e`'s field from the position it escaped from (in `c.fetch`).
    #[cold]
    #[inline(never)]
    fn unlifted(&mut self, c: SelectionContext, e: &Escape, a: u32, b: u32, ef: u32, node: u32) {
        let s = self.s;
        let mut found = Vec::new();
        self.keyless_conds((a, b), NONE, &mut found);
        for k in found {
            let child = self.escapes[k as usize];
            let pfd = e
                .field
                .written()
                .filter(|_| e.parked != NONE)
                .and_then(|f| s.field(e.ty, self.op.fields[f as usize].name));
            let cands: Vec<SubgraphId> = if child.field.chain_index().is_some() {
                vec![child.sg]
            } else {
                s.owners(
                    s.field(
                        child.ty,
                        self.op.fields[child.field.field_id() as usize].name,
                    )
                    .unwrap(),
                )
                .to_vec()
            };
            let picked = pfd.and_then(|pfd| {
                cands
                    .iter()
                    .filter(|&&g| s.owns(pfd, g))
                    .find_map(|&g| self.key_for(e.ty, g, c.sg).map(|key| (g, key)))
            });
            let Some((g, key)) = picked else {
                self.keyed_after(e, k, child, ef, node);
                continue;
            };
            let p = self.parked_keys[e.parked as usize];
            self.add_keys(PendingKeySelection {
                key_type: e.ty,
                key,
                target: g,
                req: NONE,
                hop: false,
                ..p
            });
            // lifted inside the unit already: that chain is `e`'s field with it
            let ci = match child.field.chain_index() {
                Some(ci) => ci,
                None => self.chains.add(e.field.field_id(), k, g),
            };
            self.escape_at(
                c,
                Escape {
                    sg: g,
                    field: Item::chain(ci),
                    key,
                    req: false,
                    hop: false,
                    query: false,
                    parked: NONE,
                    multi: false,
                    ..*e
                },
            );
        }
    }

    /// A chain at the root of `e`'s unit the escape site can't key: keyed
    /// from `e`'s own fetch instead, one wave later.
    #[cold]
    #[inline(never)]
    fn keyed_after(&mut self, e: &Escape, k: u32, child: Escape, ef: u32, node: u32) {
        let s = self.s;
        let pfd = e
            .field
            .written()
            .and_then(|f| s.field(e.ty, self.op.fields[f as usize].name));
        let cands: Vec<SubgraphId> = if child.field.chain_index().is_some() {
            vec![child.sg]
        } else {
            s.owners(
                s.field(
                    child.ty,
                    self.op.fields[child.field.field_id() as usize].name,
                )
                .unwrap(),
            )
            .to_vec()
        };
        let picked = pfd.and_then(|pfd| {
            cands
                .iter()
                .filter(|&&g| g != e.sg && s.owns(pfd, g))
                .find_map(|&g| self.key_for(e.ty, g, e.sg).map(|key| (g, key)))
        });
        let Some((g, key)) = picked else {
            self.record_issue(IssueKind::NoUsableKey, child.ty, NONE);
            return;
        };
        let ec = SelectionContext::new(e.sg, ef, node, e.ty, e.rel);
        self.add_keys(PendingKeySelection {
            node,
            node_ty: e.ty,
            o: e.ty,
            key_type: e.ty,
            key,
            req: NONE,
            target: g,
            from: e.sg,
            prov: NONE,
            hop: false,
            dirs: (0, 0),
        });
        let ci = match child.field.chain_index() {
            Some(ci) => ci,
            None => self.chains.add(e.field.field_id(), k, g),
        };
        self.escape_at(
            ec,
            Escape {
                sg: g,
                field: Item::chain(ci),
                key,
                req: false,
                hop: false,
                query: false,
                parked: NONE,
                multi: false,
                conds: NONE,
                ..*e
            },
        );
    }

    /// The parent field `fid` with only the lifted escape under it, planned
    /// in the escape's subgraph at the parent's type.
    #[cold]
    #[inline(never)]
    fn chain_unit(&mut self, c: SelectionContext, ci: u32) {
        let s = self.s;
        let (pfid, k) = self.chains.get(ci);
        let child = self.escapes[k as usize];
        let Some(pfd) = s.field(c.ty, self.op.fields[pfid as usize].name) else {
            return;
        };
        let fnode = self.append_node(c.node, SelectionKind::Field(pfid));
        let (path, rty) = self.child_pos(c, pfid, pfd);
        let mut n = fnode;
        if child.ty != rty {
            self.ensure(fnode, s.typename, &KeySel::default());
            n = self.append_node(fnode, SelectionKind::On(child.ty));
        }
        for guard in self.cond_list(child.conds) {
            n = self.find_cond(n, guard);
        }
        let (u, range) = self.unit(child.field, c.sg, child.ty, false);
        self.append_node(n, SelectionKind::Unit(u, child.ty));
        if range.0 != range.1 {
            self.recording.push(Escape {
                rel: path,
                ..Escape::list(child.ty, c.sg, range, pfid)
            });
        }
    }

    /// A lifted escape that reached a root field: the root field again, from
    /// a subgraph that owns both.
    #[cold]
    #[inline(never)]
    fn root_chain(&mut self, c: SelectionContext, fid: u32, k: u32, g: SubgraphId) {
        let ci = self.chains.add(fid, k, g);
        self.root_unit(c, ci, g);
    }

    fn root_unit(&mut self, c: SelectionContext, ci: u32, g: SubgraphId) {
        let f = match self.root_memo.get(&g) {
            Some(&f) => f,
            None => {
                let f = self.new_fetch(g, NONE, 0, false);
                self.root_memo.insert(g, f);
                f
            }
        };
        let (u, range) = self.escape_unit(Item::chain(ci), g, c.ty);
        // under the @skip/@include the field sits in, same as where it was written
        let mut node = self.plan.fetches[f as usize].root;
        for guard in self.cond_list(c.conds) {
            node = self.find_cond(node, guard);
        }
        if self.at_node.add_unit(node, u, NONE).is_some() {
            return;
        }
        self.append_node(node, SelectionKind::Unit(u, c.ty));
        let rc = SelectionContext::new(g, f, node, c.ty, 0);
        // deeper down, what another owner of the whole path has: from its root
        let mut tops = Vec::new();
        let split = self.split_list(g, c.ty, range, &mut Vec::new(), &mut tops);
        self.replay_one(rc, split.unwrap_or(range), 0, c.conds, (c.ty, c.ty), NONE);
        for (rf, k, g2) in tops {
            self.root_chain(c, rf, k, g2);
        }
        if self.keyless == 0 {
            return;
        }
        // split again below: the same root field from yet another owner
        let fid = self.chains.get(ci).0;
        let mut found = Vec::new();
        self.keyless_conds(range, NONE, &mut found);
        for k in found {
            let child = self.escapes[k as usize];
            match child.field.chain_index() {
                Some(ci) if child.sg != NOBODY && self.chains.get(ci).0 == fid => {
                    self.root_unit(c, ci, child.sg)
                }
                _ => self.record_issue(IssueKind::NoUsableKey, child.ty, NONE),
            }
        }
    }

    /// Another entity fetch at `ef`'s plain path may fill the same objects: the same response
    /// key in it can't be another field either (a plain copy next to a deferred one, under two
    /// union members whose field returns one entity type). Recorded like a clash in one fetch,
    /// so the second pass keys both by their typed paths
    fn clash_across(&mut self, ef: u32, ty: TypeId, key: u32, unit: u32) {
        if self.plan.stats.second_pass {
            return;
        }
        let plain = self.plan.paths.plain[self.plan.fetches[ef as usize].path as usize];
        let at = (plain, ty, key);
        let Some(&(other, f)) = self.path_units.get(&at) else {
            self.path_units.insert(at, (unit, ef));
            return;
        };
        if f != ef && other != unit && self.units_clash(other, unit) {
            self.clash.record(plain, &self.plan.paths);
        }
    }

    fn units_clash(&mut self, a: u32, b: u32) -> bool {
        let k = (a.min(b), a.max(b));
        if let Some(&r) = self.clash.memo.get(&k) {
            return r;
        }
        let r = self.clashes(a, b, &mut SmallSet::new());
        self.clash.memo.insert(k, r);
        r
    }

    /// Can't the two planned selections share one selection set: some
    /// response key is used by different fields (name, arguments, directives),
    /// here or below fields both select? `seen`: the pairs looked at so far. The first clash
    /// ends the search, so a pair met again has none. Out of time the answer doesn't matter,
    /// the plan is thrown away
    fn clashes(&mut self, a: u32, b: u32, seen: &mut SmallSet<(u32, u32)>) -> bool {
        if !seen.insert((a.min(b), a.max(b))) {
            return false;
        }
        if self.late || seen.len() & 1023 == 0 && self.past_deadline() {
            return false;
        }
        let (mut fa, mut fb) = (Vec::new(), Vec::new());
        self.fields_of(a, &mut fa);
        self.fields_of(b, &mut fb);
        self.plan.stats.compared += fa.len() + fb.len();
        let leaf = |p: &Planner, n: u32| p.plan.nodes[n as usize].first_child == NONE;
        for &(ka, na) in &fa {
            for &(kb, nb) in &fb {
                if ka != kb {
                    continue;
                }
                if !self.same_field(na, nb) {
                    return true;
                }
                if !leaf(self, na) && !leaf(self, nb) && self.clashes(na, nb, seen) {
                    return true;
                }
            }
        }
        false
    }

    /// (response key, node) for the fields selected right under `n`, through
    /// shared pieces, fragments and type conditions.
    pub(super) fn fields_of(&self, n: u32, out: &mut Vec<(u32, u32)>) {
        self.fields_below(n, &mut SmallSet::new(), out);
    }

    /// `fields_of`, each piece and fragment once however often it's referenced (`seen`)
    fn fields_below(&self, n: u32, seen: &mut SmallSet<u32>, out: &mut Vec<(u32, u32)>) {
        for c in self.plan.children(n) {
            let below = match self.plan.nodes[c as usize].kind {
                SelectionKind::Field(fid) => {
                    out.push((self.op.fields[fid as usize].key, c));
                    continue;
                }
                SelectionKind::Typed(..) => continue, // its own response key
                SelectionKind::Added(_) | SelectionKind::Req(_) => continue,
                SelectionKind::Shared(r, _) | SelectionKind::Unit(r, _) => r,
                SelectionKind::Spread(v, _) => self.plan.variants[v as usize].root,
                // only met here, below the one selection it's in
                _ => {
                    self.fields_below(c, seen, out);
                    continue;
                }
            };
            if seen.insert(below) {
                self.fields_below(below, seen, out);
            }
        }
    }

    /// Same field and arguments (directives may differ: they still merge).
    fn same_field(&self, a: u32, b: u32) -> bool {
        let (SelectionKind::Field(x), SelectionKind::Field(y)) = (
            self.plan.nodes[a as usize].kind,
            self.plan.nodes[b as usize].kind,
        ) else {
            return true;
        };
        self.same_args(x, y)
    }

    /// Written fields `x` and `y`: same name and arguments
    fn same_args(&self, x: u32, y: u32) -> bool {
        let (op, fx, fy) = (
            self.op,
            &self.op.fields[x as usize],
            &self.op.fields[y as usize],
        );
        if fx.field_signature == fy.field_signature {
            return true;
        }
        fx.name == fy.name && same_arg_set(op.text(fx.args), op.text(fy.args))
    }

    /// Written fields `x` and `y` are one field in a response: same response key, name,
    /// arguments and `@include`/`@skip`, however they're spelled. Other directives stay in
    /// the router, they don't make it another field
    pub(super) fn same_written(&self, x: u32, y: u32) -> bool {
        let (op, fx, fy) = (
            self.op,
            &self.op.fields[x as usize],
            &self.op.fields[y as usize],
        );
        fx.key == fy.key
            && super::super::cond::same_dir(op.text(fx.dirs), op.text(fy.dirs))
            && self.same_args(x, y)
    }

    /// Keyed by the field's whole written content, so the same field escaping
    /// from many spread sites is one unit.
    pub(super) fn escape_unit(
        &mut self,
        item: Item,
        sg: SubgraphId,
        ty: TypeId,
    ) -> (u32, (u32, u32)) {
        self.unit(item, sg, ty, true)
    }

    /// `split`: children another owner of the field has can come from there
    /// (`split_off`), only for units placed by `escape_at` (see `unlifted`).
    fn unit(&mut self, item: Item, sg: SubgraphId, ty: TypeId, split: bool) -> (u32, (u32, u32)) {
        let kind = item.kind();
        let content = match kind {
            ItemKind::Field(fid) => {
                let signature = self.op.fields[fid as usize].subtree_signature;
                debug_assert!(signature < Item::CHAIN, "it reads as another item");
                signature
            }
            _ => item.encoded(),
        };
        let key = UnitKey {
            content,
            split,
            sg,
            ty,
        };
        if let Some(&u) = self.planned.units.get(&key) {
            return u;
        }
        let root = self.append_node(NONE, SelectionKind::Root);
        let mark = self.recording.len();
        let pmark = self.pending_keys.len();
        let c = SelectionContext::new(sg, NONE, root, ty, 0);
        match kind {
            ItemKind::Chain(ci) => self.chain_unit(c, ci),
            ItemKind::Inline(iid) => self.walk_inline(c, iid),
            ItemKind::Spread(sid) => self.walk_spread(c, sid),
            ItemKind::Field(fid) => {
                // a field with @requires is resolved right here, at the entity root
                let fd = self.s.field(ty, self.op.fields[fid as usize].name);
                let prev = std::mem::replace(&mut self.unit_root, if split { fid } else { NONE });
                let top = std::mem::replace(&mut self.unit_top, fid);
                match fd {
                    Some(fd) if self.s.has_req(fd, sg) => {
                        let alias = self.needs_alias(c, fid, fd);
                        self.local(c, fid, fd, alias)
                    }
                    _ => self.walk_field(c, fid),
                }
                self.unit_root = prev;
                self.unit_top = top;
            }
            ItemKind::List => unreachable!("a unit is planned for what an escape fetches"),
        }
        // escaped for its type condition: the real type comes along
        if matches!(kind, ItemKind::Inline(_) | ItemKind::Spread(_)) {
            self.ensure(root, self.s.typename, &KeySel::default());
        }
        self.finish_pending(pmark);
        let start = self.escapes.len() as u32;
        self.escapes.extend(self.recording.drain(mark..));
        let u = (root, (start, self.escapes.len() as u32));
        self.planned.units.insert(key, u);
        u
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum DeepPick {
    Pending,
    Entity,
    Root(SubgraphId),
}

/// A greedy cover of the candidates by requests: a root request already made (`free`) first,
/// then whichever root or entity request covers the most of what's left, an entity request on
/// a tie. Per candidate, the root subgraph it moves to (None: it stays for an entity request).
fn deep_cover(cands: &[DeepCand], free: &[SubgraphId]) -> Vec<Option<SubgraphId>> {
    let mut pick: Vec<DeepPick> = cands
        .iter()
        .map(|c| match c.roots.iter().find(|g| free.contains(g)) {
            Some(&g) => DeepPick::Root(g),
            None => DeepPick::Pending,
        })
        .collect();
    loop {
        // (entity request?, subgraph) -> candidates it covers
        let mut count: FxMap<(bool, SubgraphId), usize> = FxMap::default();
        for (c, _) in cands
            .iter()
            .zip(&pick)
            .filter(|(_, p)| **p == DeepPick::Pending)
        {
            for &g in &c.roots {
                *count.entry((false, g)).or_default() += 1;
            }
            for &g in &c.entity {
                *count.entry((true, g)).or_default() += 1;
            }
        }
        let Some((&(entity, g), _)) = count
            .iter()
            .max_by_key(|&(&(entity, g), &n)| (n, entity, std::cmp::Reverse(g)))
        else {
            break;
        };
        for (c, p) in cands.iter().zip(&mut pick) {
            if *p != DeepPick::Pending {
                continue;
            }
            if entity && c.entity.contains(&g) {
                *p = DeepPick::Entity;
            } else if !entity && c.roots.contains(&g) {
                *p = DeepPick::Root(g);
            }
        }
    }
    pick.into_iter()
        .map(|p| match p {
            DeepPick::Root(g) => Some(g),
            DeepPick::Entity | DeepPick::Pending => None,
        })
        .collect()
}

/// A deep escape `split_deep` could move to a root request: the owners
/// that could take it there, and those that could take it by an entity
/// fetch with nothing escaping further (empty: it must move).
pub(super) struct DeepCand {
    roots: Vec<SubgraphId>,
    entity: Vec<SubgraphId>,
}

/// How `split_list` treats the deep escapes it meets (see `split_deep`)
#[derive(Default)]
pub(super) enum DeepPass {
    /// moves each one that can move, to the owner that has a root request already
    #[default]
    Greedy,
    /// moves nothing, records each one that could move. `entity_below`: something stays
    /// below the root field as an entity fetch anyway
    Dry {
        cands: Vec<DeepCand>,
        entity_below: bool,
    },
    /// moves the ones `deep_choose` picked, in the order the dry pass met them
    Picked(std::vec::IntoIter<Option<SubgraphId>>),
}

/// Fields fetched through their parent field, numbered (`Item::chain`)
#[derive(Default)]
pub(super) struct Chains {
    /// (written parent field, keyless escape it lifts)
    list: Vec<(u32, u32)>,
    /// by those two and the subgraph they go to
    ids: FxMap<(u32, u32, SubgraphId), u32>,
}

impl Chains {
    /// Escape `child` lifted onto its written parent field, both from `sg`
    fn add(&mut self, parent: u32, child: u32, sg: SubgraphId) -> u32 {
        *self.ids.entry((parent, child, sg)).or_insert_with(|| {
            self.list.push((parent, child));
            self.list.len() as u32 - 1
        })
    }

    /// (written parent field, keyless escape it lifts)
    fn get(&self, id: u32) -> (u32, u32) {
        self.list[id as usize]
    }
}

/// What an escape fetches, planned on its own (`unit`), and `Planned::units`' key
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct UnitKey {
    /// a written field's subtree signature, any other item as a number
    content: u32,
    split: bool,
    sg: SubgraphId,
    ty: TypeId,
}

// two keys that differ only in `split` share a bucket: hashing it too costs a round per lookup
impl std::hash::Hash for UnitKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (self.content, self.sg, self.ty).hash(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(roots: &[SubgraphId], entity: &[SubgraphId]) -> DeepCand {
        DeepCand {
            roots: roots.to_vec(),
            entity: entity.to_vec(),
        }
    }

    #[test]
    fn deep_cover_picks() {
        // a root request already made wins outright
        assert_eq!(deep_cover(&[cand(&[1, 2], &[3])], &[2]), [Some(2)]);
        // one entity request covers both, two root requests would be needed
        assert_eq!(
            deep_cover(&[cand(&[1], &[3]), cand(&[2], &[3])], &[]),
            [None, None]
        );
        // a tie goes to the entity request
        assert_eq!(deep_cover(&[cand(&[1], &[3])], &[]), [None]);
        // a root request covering more beats an entity request
        assert_eq!(
            deep_cover(&[cand(&[1], &[3]), cand(&[1], &[4])], &[]),
            [Some(1), Some(1)]
        );
        // must move: no entity option
        assert_eq!(deep_cover(&[cand(&[5], &[])], &[]), [Some(5)]);
    }
}
