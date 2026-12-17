//! Requests sent in parts, one per group of @fromContext values.

use super::*;

/// `,"name":value` of `alias`'s @fromContext variables and representations in one wave, each
/// name with `_{suffix}` when there are copies. The values come from `values`, the entities
/// from `part`; null values without a group, no entities without a part. Variables already in
/// `written` (another alias of the wave shares them) aren't written again.
pub(super) fn write_wave_vars<'a>(
    out: &mut Vec<u8>,
    alias: &'a Alias,
    part: Option<&Part>,
    values: Option<&Part>,
    suffix: Option<usize>,
    only: Option<&[u16]>,
    written: &mut Vec<&'a [u8]>,
) {
    let key = |out: &mut Vec<u8>, json_key: &[u8]| {
        out.push(b',');
        match suffix {
            // `"name":` → `"name_3":`
            Some(w) => {
                out.extend_from_slice(&json_key[..json_key.len() - 2]);
                out.push(b'_');
                out.extend_from_slice(w.to_string().as_bytes());
                out.extend_from_slice(b"\":");
            }
            None => out.extend_from_slice(json_key),
        }
    };
    let vars = alias.ctx.first().map_or(&[][..], |v| &v[..]);
    for (k, var) in vars.iter().enumerate() {
        if only.is_some_and(|o| !o.contains(&(k as u16))) {
            continue;
        }
        if written.contains(&&var.json_key[..]) {
            continue;
        }
        written.push(&var.json_key);
        key(out, &var.json_key);
        match values.and_then(|p| {
            p.spans
                .get(k)
                .map(|&(a, b)| &p.values[a as usize..b as usize])
        }) {
            Some(v) => out.extend_from_slice(v),
            None => out.extend_from_slice(b"null"),
        }
    }
    key(out, &alias.var_key);
    out.push(b'[');
    if let Some(p) = part {
        out.extend_from_slice(&p.reps);
    }
    out.push(b']');
}

impl<'p, 's> OperationRun<'p, 's> {
    pub(super) fn finish_part(&mut self, i: u32) {
        let left = &mut self.buffers.parts_left[i as usize];
        *left -= 1;
        if *left == 0 {
            self.finish_request(i);
        }
    }

    /// Whether request `i` has @fromContext values: sent in parts, see `prepare_parts`
    #[inline]
    pub(super) fn in_parts(&self, i: usize) -> bool {
        match &self.program.requests[i].kind {
            RequestKind::Entities(aliases) => !aliases[0].ctx.is_empty(),
            _ => false,
        }
    }

    /// Sends request `i`, an entity request with @fromContext values (see `CtxReq`): each
    /// alias's entities grouped by their values, a wave per group. `false` when there's
    /// nothing to send.
    #[cold]
    #[inline(never)]
    pub(super) fn prepare_parts(&mut self, i: u32, out: &mut Vec<PreparedRequest>) -> bool {
        let program = self.program;
        let r = &program.requests[i as usize];
        let (RequestKind::Entities(aliases), Some(ctx)) = (&r.kind, &r.ctx) else {
            return false;
        };
        if !self.conditions_met(&r.when) {
            return false;
        }
        let by_type = &ctx.by_type[..];
        let per: Vec<Vec<Part>> = aliases
            .iter()
            .map(|a| self.ctx_groups(a, by_type))
            .collect();
        let waves = per.iter().map(Vec::len).max().unwrap_or(0);
        if waves == 0 {
            return false;
        }
        // the client's variables, the same in every request
        let mut client = Vec::new();
        for &v in r.vars.iter() {
            let Some(value) = self.var_value(v) else {
                continue;
            };
            client.push(b',');
            client.extend_from_slice(&program.vars[v as usize].json_key);
            client.extend_from_slice(value);
        }
        let n_aliases = aliases.len();
        let mut targets = vec![Vec::new(); waves * n_aliases];
        let mut sends: Vec<(Group, Vec<u8>)> = Vec::new();
        let per_request = if ctx.one_per_wave {
            1
        } else {
            ctx.waves_per_request
        };
        let mut w0 = 0;
        while w0 < waves {
            let n = per_request.min(waves - w0);
            let mut vars = client.clone();
            let mut head = &r.body_prefix[..];
            for w in w0..w0 + n {
                let suffix = (n > 1).then_some(w - w0);
                // aliases can share a variable: the ones with entities in this wave go first,
                // so a shared variable gets their value, not another alias's stand-in
                let mut written = Vec::new();
                let order = (0..n_aliases)
                    .filter(|&a| per[a].get(w).is_some())
                    .chain((0..n_aliases).filter(|&a| per[a].get(w).is_none()));
                for a in order {
                    let alias = &aliases[a];
                    let part = per[a].get(w);
                    let only = match part {
                        Some(p) if !by_type.is_empty() => {
                            let (_, h, vars) = &by_type[p.rep as usize];
                            head = h;
                            Some(&vars[..])
                        }
                        _ => None,
                    };
                    // an alias with fewer groups than waves still has to send its variables, a
                    // `String!` can't be null: its first group's, with no entities
                    let values = part.or(per[a].first());
                    write_wave_vars(&mut vars, alias, part, values, suffix, only, &mut written);
                }
            }
            let mut body = if n > 1 {
                let mut body = b"{\"query\":".to_vec();
                crate::fast_exec::program::json_string(&mut body, &ctx.text(n));
                if let Some(name) = &ctx.name {
                    body.extend_from_slice(b",\"operationName\":");
                    crate::fast_exec::program::json_string(&mut body, name);
                }
                body.extend_from_slice(b",\"variables\":{");
                body
            } else {
                head.to_vec()
            };
            body.extend_from_slice(vars.get(1..).unwrap_or_default());
            body.extend_from_slice(b"}}");
            let group = if n > 1 {
                Group::copies(w0)
            } else {
                Group::single(w0)
            };
            sends.push((group, body));
            w0 += n;
        }
        for (a, groups) in per.into_iter().enumerate() {
            for (w, part) in groups.into_iter().enumerate() {
                targets[w * n_aliases + a] = part.targets;
            }
        }
        self.buffers.targets[i as usize] = targets;
        self.buffers.parts_left[i as usize] = sends.len() as u32;
        let n = program.requests.len() as u32;
        for (group, body) in sends {
            self.buffers.parts.push((i, group));
            out.push(PreparedRequest {
                ticket: Ticket(n + self.buffers.parts.len() as u32 - 1),
                body,
            });
        }
        true
    }

    /// The entities of `alias` grouped by their @fromContext values, in first-seen order;
    /// none when it doesn't run.
    pub(super) fn ctx_groups(&mut self, alias: &Alias, by_type: &[TypeSplit]) -> Vec<Part> {
        if !self.conditions_met(&alias.when) {
            return Vec::new();
        }
        // the entities with their ancestors
        let mut found: Vec<(u32, u32, u32)> = Vec::new();
        let mut ancs: Vec<Cell> = Vec::new();
        let mut chain: Vec<Cell> = Vec::new();
        for (pi, path) in alias.paths.iter().enumerate() {
            let vars = &alias.ctx[pi];
            self.walk_anc(
                self.root, path, 0, &mut chain, vars, pi as u32, &mut found, &mut ancs,
            );
        }
        let typename = self.program.classes[alias.class as usize].typename;
        let mut by_values: FxMap<Vec<u8>, usize> = FxMap::default();
        let mut groups: Vec<Part> = Vec::new();
        let mut values = Vec::new();
        let mut spans = Vec::new();
        for &(first, pi, start) in &found {
            values.clear();
            spans.clear();
            for (v, var) in alias.ctx[pi as usize].iter().enumerate() {
                values.push(b',');
                values.extend_from_slice(&var.json_key);
                let at = values.len() as u32;
                let anc = ancs[start as usize + v];
                if !var
                    .sources
                    .iter()
                    .any(|s| self.ctx_value(anc, s, &mut values))
                {
                    values.extend_from_slice(b"null");
                }
                spans.push((at, values.len() as u32));
            }
            let rep = if !by_type.is_empty() {
                let r = self.split_type(by_type, typename, first);
                values.extend_from_slice(&r.to_le_bytes());
                r
            } else {
                0
            };
            let g = match by_values.get(&values) {
                Some(&g) => g,
                None => {
                    by_values.insert(values.clone(), groups.len());
                    groups.push(Part {
                        values: values.clone(),
                        spans: spans.clone(),
                        rep,
                        ..Part::default()
                    });
                    groups.len() - 1
                }
            };
            let part = &mut groups[g];
            let at = self.part_rep(
                alias,
                typename,
                first,
                &mut part.reps,
                part.count,
                &mut part.seen,
            );
            if let Some(idx) = at {
                if idx == part.count {
                    part.count += 1;
                }
                part.targets.push((first, idx));
            }
        }
        groups.retain(|g| g.count > 0);
        groups
    }

    /// The index in `by_type` of the entity at `first`'s type (0 when it isn't there)
    pub(super) fn split_type(&self, by_type: &[TypeSplit], typename: u16, first: u32) -> u32 {
        let Some(n) = self.typename(first, typename) else {
            return 0;
        };
        by_type.iter().position(|(t, _, _)| &**t == n).unwrap_or(0) as u32
    }

    /// `collect`'s work for one entity of a request sent in parts: writes its representation
    /// into `reps` unless the same one is there. Its index there, `None` when it can't be sent.
    /// ponytail: the same as `collect`'s loop body (without entity reuse), apart so that one
    /// stays as it is
    pub(super) fn part_rep(
        &mut self,
        alias: &Alias,
        typename: u16,
        first: u32,
        reps: &mut Vec<u8>,
        count: u32,
        seen: &mut FxMap<u64, u32>,
    ) -> Option<u32> {
        let name = self.typename(first, typename);
        let r = match name {
            Some(n) => alias
                .reps
                .iter()
                .position(|r| r.names.iter().any(|t| &**t == n)),
            None if alias.reps.len() == 1 => Some(0),
            None => None,
        }?;
        let rep = &alias.reps[r];
        if !self.conditions_met(&rep.when) {
            return None;
        }
        let tn = match typename {
            NO_FIELD => Cell::Missing,
            t => self.arena.cells[(first + t as u32) as usize],
        };
        let h = self.fingerprint(&rep.fields, first, mix_cell(&self.arena, r as u64, tn))?;
        if let Some(&idx) = seen.get(&h) {
            return Some(idx);
        }
        let start = reps.len();
        if count > 0 {
            reps.push(b',');
        }
        reps.extend_from_slice(b"{\"__typename\":");
        if !rep.send_as.is_empty() {
            reps.extend_from_slice(&rep.send_as);
        } else if tn != Cell::Missing {
            write_cell_raw(&self.arena, tn, reps);
        } else if rep.types.len() == 1 {
            crate::fast_exec::program::json_string(reps, self.schema.type_name(rep.types[0]));
        } else {
            reps.truncate(start);
            return None;
        }
        if !self.write_fields(&rep.fields, first, reps, true) {
            reps.truncate(start);
            return None;
        }
        reps.push(b'}');
        seen.insert(h, count);
        Some(count)
    }

    /// `walk`, keeping for each entity the ancestors `vars` read from: pushes
    /// (entity, `pi`, where its ancestors start in `ancs`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn walk_anc(
        &self,
        cell: Cell,
        path: &[Step],
        k: usize,
        chain: &mut Vec<Cell>,
        vars: &[CtxVar],
        pi: u32,
        found: &mut Vec<(u32, u32, u32)>,
        ancs: &mut Vec<Cell>,
    ) {
        match cell {
            Cell::List { start, len } => {
                for j in 0..len {
                    let item = self.arena.items[(start + j) as usize];
                    self.walk_anc(item, path, k, chain, vars, pi, found, ancs);
                }
            }
            Cell::Object { class, first } => {
                chain.truncate(k);
                chain.push(cell);
                if k == path.len() {
                    found.push((first, pi, ancs.len() as u32));
                    for v in vars {
                        ancs.push(
                            chain
                                .get(v.depth as usize)
                                .copied()
                                .unwrap_or(Cell::Missing),
                        );
                    }
                    return;
                }
                let step = path[k];
                if step.field == NO_FIELD || !self.is_in(class, first, step.on) {
                    return;
                }
                let next = self.arena.cells[(first + step.field as u32) as usize];
                self.walk_anc(next, path, k + 1, chain, vars, pi, found, ancs);
            }
            _ => {}
        }
    }

    /// Whether the object is of a type in set `on` (`NO_SET`: any)
    pub(super) fn is_in(&self, class: u32, first: u32, on: u32) -> bool {
        if on == NO_SET {
            return true;
        }
        let tn = self.typename(first, self.program.classes[class as usize].typename);
        let names = &self.program.type_sets[on as usize];
        tn.is_some_and(|n| names.iter().any(|t| &**t == n))
    }

    /// Writes the value at `steps` from `cell` (lists element by element). `false` when it
    /// doesn't lead anywhere (missing field, another type).
    /// ponytail: an object value is written as null; the selections seen end at leaves
    pub(super) fn ctx_value(&self, cell: Cell, steps: &[Step], out: &mut Vec<u8>) -> bool {
        match cell {
            Cell::Missing => false,
            Cell::Null => {
                out.extend_from_slice(b"null");
                true
            }
            Cell::List { start, len } if !steps.is_empty() => {
                out.push(b'[');
                for j in 0..len {
                    if j > 0 {
                        out.push(b',');
                    }
                    let item = self.arena.items[(start + j) as usize];
                    if !self.ctx_value(item, steps, out) {
                        out.extend_from_slice(b"null");
                    }
                }
                out.push(b']');
                true
            }
            _ if steps.is_empty() => {
                write_cell_raw(&self.arena, cell, out);
                true
            }
            Cell::Object { class, first } => {
                let step = steps[0];
                if step.field == NO_FIELD || !self.is_in(class, first, step.on) {
                    return false;
                }
                let next = self.arena.cells[(first + step.field as u32) as usize];
                self.ctx_value(next, &steps[1..], out)
            }
            _ => false,
        }
    }
}
