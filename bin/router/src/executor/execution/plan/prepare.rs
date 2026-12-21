//! What a request sends: the entities it's for, found by walking paths in the response.

use super::*;

pub(super) fn flatten(arena: &Arena, cell: Cell, out: &mut Vec<Cell>) {
    match cell {
        Cell::Object { .. } => out.push(cell),
        Cell::List { start, len } => {
            let items = arena.list(start, len);
            out.reserve(items.len());
            for &item in items {
                match item {
                    Cell::Object { .. } => out.push(item),
                    Cell::List { .. } => flatten_nested(arena, item, out),
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

#[inline(never)]
pub(super) fn flatten_nested(arena: &Arena, cell: Cell, out: &mut Vec<Cell>) {
    flatten(arena, cell, out)
}

impl<'p, 's> OperationRun<'p, 's> {
    /// The body of request `i`, `None` when there's nothing to send.
    pub(super) fn prepare(&mut self, i: u32) -> Option<Vec<u8>> {
        let program = self.program;
        let r = &program.requests[i as usize];
        if !self.conditions_met(&r.when) {
            return None;
        }
        // a query merged in at a path goes only when there's something at that path
        if let RequestKind::Query(path) = &r.kind {
            let mut found = std::mem::take(&mut self.buffers.found);
            found.clear();
            self.walk(path, &mut found);
            let none = found.is_empty();
            self.buffers.found = found;
            if none {
                return None;
            }
        }
        let hint = r.last_body_size.load(std::sync::atomic::Ordering::Relaxed) as usize;
        let mut body = Vec::with_capacity(hint.max(r.body_prefix.len()) + 64);
        body.extend_from_slice(&r.body_prefix);
        // the variables object starts after `body_prefix`: entries are comma-separated
        let variables_start = body.len();
        let separate = |body: &mut Vec<u8>| {
            if body.len() > variables_start {
                body.push(b',');
            }
        };
        for &v in r.vars.iter() {
            let Some(value) = self.var_value(v) else {
                continue;
            };
            separate(&mut body);
            body.extend_from_slice(&program.vars[v as usize].json_key);
            body.extend_from_slice(value);
        }
        if let RequestKind::Entities(aliases) = &r.kind {
            let mut targets = std::mem::take(&mut self.buffers.targets[i as usize]);
            targets.resize_with(aliases.len(), Vec::new);
            let mut any = false;
            // the alias whose walk is in `found`: aliases of one request often walk the same
            // paths, and nothing merges between them
            let mut walked: Option<&Alias> = None;
            for (a, alias) in aliases.iter().enumerate() {
                let mut t = std::mem::take(&mut targets[a]);
                t.clear();
                // every alias gets its variable, `[]` when it's off or has nothing: the text
                // declares them all non-null
                separate(&mut body);
                body.extend_from_slice(&alias.var_key);
                body.push(b'[');
                if self.conditions_met(&alias.when) {
                    let same = walked.is_some_and(|w| w.paths == alias.paths);
                    walked = Some(alias);
                    if self.collect(alias, same, &mut body, &mut t) > 0 {
                        any = true;
                    }
                }
                body.push(b']');
                targets[a] = t;
            }
            self.buffers.targets[i as usize] = targets;
            if !any {
                return None;
            }
        }
        // no variables: no `"variables":{}` either
        if body.len() == variables_start {
            body.truncate(body.len() - b",\"variables\":{".len());
            body.push(b'}');
        } else {
            body.extend_from_slice(b"}}");
        }
        r.last_body_size
            .store(body.len() as u32, std::sync::atomic::Ordering::Relaxed);
        Some(body)
    }

    /// Where entity `index` of an entity request's alias (`_entities`, or `_e<n>` when there are
    /// several) landed in the response: keys and list indexes from the root, one path per place
    /// (an entity asked for at several places is sent once). For errors only, it walks the
    /// alias's paths again.
    pub fn entity_target_paths(
        &self,
        ticket: Ticket,
        alias: &str,
        index: u32,
    ) -> Option<Vec<Vec<PathSeg<'p>>>> {
        let (request, group) = self.part_of(ticket);
        let r = &self.program.requests[request as usize];
        let RequestKind::Entities(aliases) = &r.kind else {
            return None;
        };
        // copies of the aliases end in `_<k>`, the wave after the part's first
        let (alias, wave) = if group.has_copies() {
            let (name, k) = alias.rsplit_once('_')?;
            (name, group.first_wave() + k.parse::<usize>().ok()?)
        } else {
            (alias, group.first_wave())
        };
        let a = match alias.strip_prefix("_e") {
            Some(n) if aliases.len() > 1 => n.parse::<usize>().ok()?,
            _ if alias == "_entities" => 0,
            _ => return None,
        };
        // sent in parts: the targets are per wave and alias, see `prepare_parts`
        let at = if r.ctx.is_some() {
            wave * aliases.len() + a
        } else {
            a
        };
        let targets = self.buffers.targets.get(request as usize)?.get(at)?;
        let alias_paths = &aliases.get(a)?.paths;
        // an object can sit at several places too: merged duplicates share what's under them
        let mut objects: Vec<u32> = (targets.iter().filter(|t| t.entity == index))
            .map(|t| t.object)
            .collect();
        objects.sort_unstable();
        objects.dedup();
        let mut paths = Vec::new();
        for steps in alias_paths.iter() {
            self.find_paths(self.root, steps, &objects, &mut Vec::new(), &mut paths);
        }
        Some(paths)
    }

    /// Every path along `steps` that ends at one of `objects` (sorted)
    pub(super) fn find_paths(
        &self,
        cell: Cell,
        steps: &[crate::fast_exec::program::Step],
        objects: &[u32],
        path: &mut Vec<PathSeg<'p>>,
        out: &mut Vec<Vec<PathSeg<'p>>>,
    ) {
        match cell {
            Cell::List { start, len } => {
                for i in 0..len {
                    path.push(PathSeg::Index(i as usize));
                    let item = self.arena.items[(start + i) as usize];
                    self.find_paths(item, steps, objects, path, out);
                    path.pop();
                }
            }
            Cell::Object { class, first } => {
                let Some((step, rest)) = steps.split_first() else {
                    if objects.binary_search(&first).is_ok() {
                        out.push(path.clone());
                    }
                    return;
                };
                if step.field == NO_FIELD {
                    return;
                }
                let program = self.program;
                if step.on != NO_SET {
                    let tn = self.typename(first, program.classes[class as usize].typename);
                    let names = &program.type_sets[step.on as usize];
                    if !tn.is_some_and(|n| names.iter().any(|t| &**t == n)) {
                        return;
                    }
                }
                path.push(PathSeg::Key(
                    program.classes[class as usize].keys[step.field as usize].name(),
                ));
                let v = self.arena.cells[(first + step.field as u32) as usize];
                self.find_paths(v, rest, objects, path, out);
                path.pop();
            }
            _ => {}
        }
    }

    /// The `__typename` of the object at `first`, quotes and all
    #[inline]
    pub(crate) fn typename(&self, first: u32, typename: u16) -> Option<&[u8]> {
        if typename == NO_FIELD {
            return None;
        }
        self.arena
            .raw(self.arena.cells[(first + typename as u32) as usize])
    }

    /// The type of the object at `first` from its `__typename` cell, `NONE` when unknown
    pub(crate) fn type_of(&self, first: u32, typename: u16) -> TypeId {
        if typename == NO_FIELD {
            return NONE;
        }
        let cell = self.arena.cells[(first + typename as u32) as usize];
        let Some(name) = self.arena.plain_str(cell) else {
            return NONE;
        };
        std::str::from_utf8(name)
            .ok()
            .and_then(|n| self.schema.type_by_name(n))
            .unwrap_or(NONE)
    }

    /// The objects at the end of `path`, lists flattened, into `out`.
    pub(crate) fn walk(&mut self, path: &Path, out: &mut Vec<Cell>) {
        let Some((last, prefix)) = path.split_last() else {
            flatten(&self.arena, self.root, out);
            return;
        };
        // A missing field makes the whole path empty. Leave previously
        // collected paths in `out` alone.
        if path.iter().any(|s| s.field == NO_FIELD) {
            return;
        }
        let Some((head, rest)) = prefix.split_first() else {
            self.step(self.root, *last, out);
            return;
        };
        let mut frontier = std::mem::take(&mut self.buffers.frontier);
        let mut next = std::mem::take(&mut self.buffers.next);
        frontier.clear();
        self.step(self.root, *head, &mut frontier);
        for step in rest {
            if frontier.is_empty() {
                break;
            }
            next.clear();
            for &cell in &frontier {
                self.step(cell, *step, &mut next);
            }
            std::mem::swap(&mut frontier, &mut next);
        }
        // step already flattens the result. Write the widest level directly
        // to the destination instead of building and copying another frontier.
        for &cell in &frontier {
            self.step(cell, *last, out);
        }
        self.buffers.frontier = frontier;
        self.buffers.next = next;
    }

    fn step(&self, cell: Cell, step: Step, out: &mut Vec<Cell>) {
        match cell {
            Cell::Object { class, first } => {
                if step.on != NO_SET {
                    let tn = self.typename(first, self.program.classes[class as usize].typename);
                    let names = &self.program.type_sets[step.on as usize];
                    if !tn.is_some_and(|n| names.iter().any(|t| &**t == n)) {
                        return;
                    }
                }
                let v = self.arena.cells[(first + step.field as u32) as usize];
                flatten(&self.arena, v, out);
            }
            Cell::List { start, len } => {
                for &item in self.arena.list(start, len) {
                    self.step(item, step, out);
                }
            }
            _ => {}
        }
    }
}
