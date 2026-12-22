//! The parts of a response with @defer: which are ready, and what each one carries.

use super::*;

impl<'a> Incremental<'a> {
    /// `errors` on the span and in the metrics, as found: before the plugins' hooks
    pub(super) fn record_found(&self, errors: &[GraphQLError]) {
        if let Some(record) = self.record.filter(|_| !errors.is_empty()) {
            record(errors);
        }
    }

    /// Masking, the last thing before `errors` go out
    pub(super) fn mask(&self, errors: &mut [GraphQLError]) {
        if let Some(masking) = self.masking {
            errors.iter_mut().for_each(|error| masking.apply(error));
        }
    }

    pub(super) fn trim_errors(run: &OperationRun, p: &mut Pending) {
        for error in &mut p.errors {
            let matched = Self::matched(run, &p.at, error).unwrap_or(0);
            truncate_path(error, matched);
        }
    }

    /// The part request `r`'s data goes out in
    pub(super) fn part_of_request(run: &OperationRun, r: u32) -> Part {
        let program = run.program;
        match program.deferred_requests.iter().find(|d| d.request == r) {
            Some(d) => run.buffers.effective_blocks[d.block as usize],
            None => Part::Primary,
        }
    }

    /// Takes the errors the run collected since the last call, they came with request `last`
    pub(crate) fn take_errors(&mut self, run: &mut OperationRun, last: Option<u32>) {
        if !run.buffers.errors.is_empty() {
            self.collect_errors(run, last);
        }
    }

    #[cold]
    #[inline(never)]
    fn collect_errors(&mut self, run: &mut OperationRun, last: Option<u32>) {
        let bytes = std::mem::take(&mut run.buffers.errors);
        run.buffers.error_count = 0;
        let list = crate::executor::projection::response::read_run_errors(&bytes);
        let deferred = last.map(|r| (Self::part_of_request(run, r), r));
        let Some((part, request)) = deferred.filter(|&(part, _)| part != Part::Primary) else {
            self.primary_errors
                .extend(list.into_iter().map(|e| (last, e)));
            return;
        };
        self.record_found(&list);
        self.waiting
            .extend(list.into_iter().map(|e| (part, request, e)));
    }

    /// Takes the bodies with `extensions` the run has since the last call, they came with
    /// request `last`
    pub(crate) fn take_extensions(
        &mut self,
        run: &OperationRun,
        last: Option<u32>,
        bodies: &[(bytes::Bytes, u32, u32)],
    ) {
        let seen = self.extensions_seen as usize;
        if bodies.len() <= seen {
            return;
        }
        let part = last.map_or(Part::Primary, |r| Self::part_of_request(run, r));
        self.extensions[part.slot()].extend_from_slice(&bodies[seen..]);
        self.extensions_seen = bodies.len() as u32;
    }

    /// Part `part`'s `extensions` member, with its comma
    pub(super) fn write_extensions(&mut self, part: Part, out: &mut Vec<u8>) {
        let bodies = std::mem::take(&mut self.extensions[part.slot()]);
        self.write_merged_extensions(&bodies, part, out);
    }

    /// `,"extensions":…` of `bodies` (the subgraphs' `extensions`) merged, for `part`
    fn write_merged_extensions(
        &self,
        bodies: &[(bytes::Bytes, u32, u32)],
        part: Part,
        out: &mut Vec<u8>,
    ) {
        let Some(merge) = self.merge else { return };
        let merged = merge(bodies, part == Part::Primary);
        if !merged.is_empty() {
            out.extend_from_slice(b",\"extensions\":");
            out.extend_from_slice(&merged);
        }
    }

    /// Per part, whether a request it waits for isn't done
    pub(super) fn busy(run: &OperationRun) -> Vec<bool> {
        let program = run.program;
        let mut busy = vec![false; program.blocks.len() + 1];
        let mut deferred = vec![false; program.requests.len()];
        for d in program.deferred_requests.iter() {
            deferred[d.request as usize] = true;
            if !run.is_request_finished(d.request) {
                busy[run.buffers.effective_blocks[d.block as usize].slot()] = true;
            }
        }
        busy[0] |= (0..program.requests.len() as u32)
            .any(|r| !deferred[r as usize] && !run.is_request_finished(r));
        busy
    }

    /// At most one payload per read. True once the last one is out.
    pub(crate) fn step<'p>(
        &mut self,
        run: &mut OperationRun<'p, 'p>,
        mut hooks: Option<Hooks<'_, 'p>>,
        out: &mut Vec<Vec<u8>>,
    ) -> bool {
        let busy = Self::busy(run);
        let ready = |p: &Pending| !busy[Part::Deferred(p.at.block).slot()];
        if !self.primary_sent {
            if busy[0] {
                return false;
            }
            run.ensure_root();
            let Some(body) = self.primary(run, hooks.as_mut()) else {
                self.pending.clear();
                return true;
            };
            out.push(body);
            self.primary_sent = true;
            self.ready = self.pending.iter().any(ready);
            return self.pending.is_empty();
        }
        let Some(first) = self.pending.iter().position(ready) else {
            return self.pending.is_empty();
        };
        // All answers since the previous payload share one hook pass. If the
        // deadline wins first they share that pass with the timeout instead.
        if !self.waiting.is_empty() {
            let leftovers = self.route(run, Vec::new(), Vec::new(), Vec::new(), hooks.as_mut());
            self.pending[first].errors.extend(leftovers);
        }
        // All announced parts ready now share this update. Children it
        // announces can go out on the next read.
        let (mut going, waiting): (Vec<_>, _) = std::mem::take(&mut self.pending)
            .into_iter()
            .partition(ready);
        // One entity can be at two places. A part leaves out what others delivered there, and that is
        // known by block and entity: every place of a block is written before the next block looks.
        going.sort_by_key(|p| p.at.block);
        self.pending = waiting;
        self.index = PartIndex::default();
        out.push(self.later(run, going, hooks.as_mut()));
        self.ready = self.pending.iter().any(ready);
        self.pending.is_empty()
    }

    /// Gives the parts one written part found their ids, a fragment's objects together
    pub(super) fn announce(&mut self, mut found: Vec<DeferInstance>) {
        found.sort_by_key(|i| i.block);
        for at in found {
            self.pending.push(Pending {
                id: self.next_id,
                at,
                errors: Vec::new(),
            });
            self.next_id += 1;
        }
    }

    pub(super) fn primary<'p>(
        &mut self,
        run: &mut OperationRun<'p, 'p>,
        mut hooks: Option<&mut Hooks<'_, 'p>>,
    ) -> Option<Vec<u8>> {
        let mut body = b"{\"data\":".to_vec();
        let mut extensions = Vec::new();
        self.write_extensions(Part::Primary, &mut extensions);
        let (mut errors, mut origins) = (Vec::new(), Vec::new());
        if !self.primary_errors.is_empty() {
            (errors, origins) = with_origins(std::mem::take(&mut self.primary_errors));
        }
        self.record_found(&errors);
        if let Some(hooks) = hooks.as_mut() {
            let members = extensions
                .strip_prefix(b",\"extensions\":")
                .unwrap_or_default()
                .to_vec();
            // more parts come when a fragment is deferred, like the run plans it
            let has_next = run
                .buffers
                .effective_blocks
                .iter()
                .enumerate()
                .any(|(b, &part)| part == Part::Deferred(b as u16));
            let before = if errors.is_empty() {
                Vec::new()
            } else {
                errors.clone()
            };
            let (edited, members, patches) = (hooks.primary)(run, errors, members, has_next)?;
            errors = edited;
            if !errors.is_empty() {
                origins = origins_after_hooks(before, origins, &errors);
            }
            self.patches = patches;
            extensions.clear();
            if !members.is_empty() {
                extensions.extend_from_slice(b",\"extensions\":");
                extensions.extend_from_slice(&members);
            }
        }
        let written = primary(run, self.rejected, self.patches.as_ref(), &mut body);
        let nulls = self.null_errors(
            run,
            written.nulls,
            &errors,
            &[],
            &mut Explanations::default(),
        );
        self.record_found(&nulls);
        self.announce(written.announced_parts);
        let errors = self.route(run, errors, origins, nulls, hooks);
        Some(self.finish_primary(run, body, errors, &extensions))
    }

    /// The primary part's payload after its `data`, its `errors` recorded already
    pub(super) fn finish_primary(
        &mut self,
        run: &OperationRun,
        mut body: Vec<u8>,
        mut errors: Vec<GraphQLError>,
        extensions: &[u8],
    ) -> Vec<u8> {
        for error in &mut errors {
            cut_to_selection(run, error);
        }
        self.mask(&mut errors);
        write_errors(&mut body, &errors);
        self.error_count += errors.len();
        body.extend_from_slice(extensions);
        if self.format == IncrementalFormat::Spec && !self.pending.is_empty() {
            body.push(b',');
            write_pending(run, &self.pending, &mut body);
        }
        // a v0.2 response that's one payload after all has no `hasNext`, the spec says so
        if !self.pending.is_empty() || self.format == IncrementalFormat::Legacy {
            write_has_next(&mut body, !self.pending.is_empty());
        }
        body.push(b'}');
        body
    }

    /// A payload with the parts in `ready`, and the parts they announce
    pub(super) fn later(
        &mut self,
        run: &OperationRun,
        ready: Vec<Pending>,
        mut hooks: Option<&mut Hooks<'_, '_>>,
    ) -> Vec<u8> {
        let mut generated = Vec::new();
        let mut explanations = Explanations::default();
        let mut owners = Vec::new();
        let from = self.pending.len();
        let mut delivered: Vec<Delivered> = Vec::with_capacity(ready.len());
        let mut part_data = std::mem::take(&mut self.part_data);
        part_data.clear();
        // only with an error so far
        let mut repeats = self.request_errors.take().map(|e| Repeats::new(run, e));
        for mut p in ready {
            let start = part_data.len();
            let (mut found, data) = match part(
                run,
                self.rejected,
                self.patches.as_ref(),
                &self.went_out,
                &p.at,
                &mut part_data,
            ) {
                Ok(written) => {
                    // the parts after it in this payload see what it delivered
                    self.went_out.insert((p.at.block, p.at.first));
                    let first_child = self.pending.len();
                    self.announce(written.announced_parts);
                    // Keep the full path until the last nested part has had a look.
                    let mut kept = Vec::new();
                    for error in std::mem::take(&mut p.errors) {
                        let floor = Self::matched(run, &p.at, &error).unwrap_or(0);
                        match self.owner(run, &error, first_child, floor) {
                            Some((c, _)) => self.pending[c].errors.push(error),
                            None => kept.push(error),
                        }
                    }
                    p.errors = kept;
                    (written.nulls, Some(start..part_data.len()))
                }
                Err(Failed(found)) => (found, None),
            };
            // Cut internal keys back to the failed object before checking its nulls.
            Self::trim_errors(run, &mut p);
            if let Some(repeats) = &mut repeats {
                let written = data.clone().map(|data| &part_data[data]);
                repeats.explain(run, &self.went_out, &p.at, written, &mut found);
            }
            if !found.is_empty() {
                let nulls =
                    self.null_errors(run, found, &p.errors, &p.at.objects, &mut explanations);
                owners.extend(std::iter::repeat_n(delivered.len(), nulls.len()));
                generated.extend(nulls);
            }
            delivered.push((p, data));
        }
        self.place_children(run, &mut delivered[0].0.errors);
        if !generated.is_empty() {
            self.record_found(&generated);
            let mut status = StatusCode::OK;
            let mut index = PartIndex::default();
            if hooks.is_some() {
                for (p, _) in &delivered {
                    index.add(p);
                }
            }
            for (mut error, source) in generated.into_iter().zip(owners) {
                let Some(hooks) = hooks.as_mut() else {
                    delivered[source].0.errors.push(error);
                    continue;
                };
                (error, status) = (hooks.error)(error, status);
                let best = index
                    .candidates(&error)
                    .filter_map(|i| {
                        let p = &delivered[i].0;
                        Some((Self::matched(run, &p.at, &error)?, i == source, i))
                    })
                    .max();
                let (floor, _, i) = best.unwrap_or((0, false, source));
                if let Some((child, _)) = self.owner(run, &error, 0, floor) {
                    self.pending[child].errors.push(error);
                } else {
                    delivered[i].0.errors.push(error);
                }
            }
        }
        let trimmed = repeats.is_some();
        let mut repeated = 0;
        if let Some(repeats) = repeats {
            repeated = repeats.add_to(run, &mut delivered);
            self.request_errors = Some(repeats.errors);
        }
        for (p, data) in delivered.iter_mut() {
            if !trimmed {
                Self::trim_errors(run, p);
            }
            self.mask(&mut p.errors);
            // a part that went null without an error of its own gets the generic one
            if let Some(record) = self
                .record
                .filter(|_| data.is_none() && p.errors.is_empty())
            {
                record(&[GraphQLError::from(NULL_ERROR)]);
            }
        }
        let has_next = !self.pending.is_empty();
        let mut body = b"{".to_vec();
        match self.format {
            IncrementalFormat::Spec => {
                if from < self.pending.len() {
                    write_pending(run, &self.pending[from..], &mut body);
                    body.push(b',');
                }
                let mut first = true;
                for (p, data) in &delivered {
                    let Some(data) = data else { continue };
                    let data = &part_data[data.clone()];
                    if p.errors.is_empty() && data == b"{}" {
                        continue;
                    }
                    body.extend_from_slice(if first { b"\"incremental\":[" } else { b"," });
                    first = false;
                    write_id(&mut body, p.id);
                    body.extend_from_slice(b",\"data\":");
                    body.extend_from_slice(data);
                    write_errors(&mut body, &p.errors);
                    body.push(b'}');
                }
                if !first {
                    body.extend_from_slice(b"],");
                }
                body.extend_from_slice(b"\"completed\":[");
                for (n, (p, data)) in delivered.iter().enumerate() {
                    if n > 0 {
                        body.push(b',');
                    }
                    write_id(&mut body, p.id);
                    if data.is_none() {
                        write_null_errors(&p.at, &p.errors, &mut body);
                    }
                    body.push(b'}');
                }
                body.push(b']');
            }
            IncrementalFormat::Legacy => {
                body.extend_from_slice(b"\"incremental\":[");
                for (n, (p, data)) in delivered.iter().enumerate() {
                    if n > 0 {
                        body.push(b',');
                    }
                    body.extend_from_slice(b"{\"data\":");
                    let written = data
                        .as_ref()
                        .map_or(&b"null"[..], |r| &part_data[r.clone()]);
                    body.extend_from_slice(written);
                    body.extend_from_slice(b",\"path\":");
                    p.at.write_path_json(&mut body);
                    write_label(run.program, &p.at, &mut body);
                    if data.is_none() {
                        write_null_errors(&p.at, &p.errors, &mut body);
                    } else {
                        write_errors(&mut body, &p.errors);
                    }
                    body.push(b'}');
                }
                body.push(b']');
            }
        }
        for (p, data) in &delivered {
            self.error_count += p.errors.len().max(usize::from(data.is_none()));
        }
        // these count with the part their request's error goes with
        self.error_count -= repeated;
        // Each part's slot is emptied when it's taken, so a block delivered twice adds nothing
        // the second time.
        let mut bodies = Vec::new();
        for (p, _) in &delivered {
            bodies.append(&mut self.extensions[Part::Deferred(p.at.block).slot()]);
        }
        if !bodies.is_empty() {
            let part = Part::Deferred(delivered[0].0.at.block);
            self.write_merged_extensions(&bodies, part, &mut body);
        }
        write_has_next(&mut body, has_next);
        body.push(b'}');
        self.part_data = part_data;
        body
    }

    /// The payload that ends the response early (it timed out): every announced part fails
    /// with `error` after the errors already in for it.
    pub(crate) fn fail_pending<'p>(
        &mut self,
        program: &ExecutionProgram,
        selection: impl FnOnce() -> OperationRun<'p, 'p>,
        error: GraphQLError,
        on_error: &mut dyn FnMut(Vec<GraphQLError>) -> Vec<GraphQLError>,
    ) -> Option<Vec<u8>> {
        if self.pending.is_empty() {
            return None;
        }
        let (blocks, mut batch): (Vec<_>, Vec<_>) =
            (self.waiting.drain(..).map(|(block, _, e)| (block, e))).unzip();
        self.record_found(std::slice::from_ref(&error));
        batch.push(error.clone());
        // the hooks give one error back per error
        let mut batch = on_error(batch);
        let mut error = batch.pop().unwrap_or(error);
        let run = (error.path.is_some()
            || !batch.is_empty()
            || !self.unplaced.is_empty()
            || self.pending.iter().any(|p| !p.errors.is_empty()))
        .then(selection);
        if let Some(run) = &run {
            let incoming = blocks.into_iter().zip(batch);
            for (mut block, e) in std::mem::take(&mut self.unplaced)
                .into_iter()
                .chain(incoming)
            {
                self.index_pending();
                while let Part::Deferred(b) = block {
                    if self.has_block(b) {
                        break;
                    }
                    block = program.blocks[b as usize].parent;
                }
                let mut leftovers = Vec::new();
                self.place(run, block, e, &mut leftovers);
                self.pending[0].errors.extend(leftovers);
            }
        }
        // Every pending part fails. Only the matching one gets the edited path.
        let selected = run.as_ref().and_then(|run| self.owner(run, &error, 0, 0));
        let mut pending = std::mem::take(&mut self.pending);
        if let Some(run) = &run {
            for p in &mut pending {
                Self::trim_errors(run, p);
                self.mask(&mut p.errors);
            }
        }
        self.mask(std::slice::from_mut(&mut error));
        let with_path = selected.map(|(i, len)| {
            truncate_path(&mut error, len);
            (i, sonic_rs::to_string(&error).unwrap_or_default())
        });
        error.path = None;
        let bare = sonic_rs::to_string(&error).unwrap_or_default();
        let timeout = |n| match &with_path {
            Some((i, text)) if *i == n => text.as_str(),
            _ => bare.as_str(),
        };
        let mut body = b"{".to_vec();
        match self.format {
            IncrementalFormat::Spec => {
                body.extend_from_slice(b"\"completed\":[");
                for (n, p) in pending.iter().enumerate() {
                    if n > 0 {
                        body.push(b',');
                    }
                    write_id(&mut body, p.id);
                    write_failed(&mut body, &p.errors, timeout(n));
                    body.push(b'}');
                }
            }
            IncrementalFormat::Legacy => {
                body.extend_from_slice(b"\"incremental\":[");
                for (n, p) in pending.iter().enumerate() {
                    if n > 0 {
                        body.push(b',');
                    }
                    body.extend_from_slice(b"{\"data\":null,\"path\":");
                    p.at.write_path_json(&mut body);
                    write_label(program, &p.at, &mut body);
                    write_failed(&mut body, &p.errors, timeout(n));
                    body.push(b'}');
                }
            }
        }
        body.push(b']');
        self.error_count += pending.iter().map(|p| p.errors.len() + 1).sum::<usize>();
        // the `extensions` that came in for the parts failed here go out with them
        let mut bodies = Vec::new();
        for b in 0..self.extensions.len() {
            bodies.append(&mut self.extensions[b]);
        }
        if !bodies.is_empty() {
            let part = Part::Deferred(pending[0].at.block);
            self.write_merged_extensions(&bodies, part, &mut body);
        }
        write_has_next(&mut body, false);
        body.push(b'}');
        Some(body)
    }
}
