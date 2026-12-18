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

    fn trim_errors(run: &OperationRun, p: &mut Pending) {
        for error in &mut p.errors {
            let matched = Self::matched(run, &p.at, error).unwrap_or(0);
            truncate_path(error, matched);
        }
    }

    /// The part request `r`'s data goes out in
    pub(super) fn part_of_request(run: &OperationRun, r: u32) -> u32 {
        let program = run.program;
        match program.block_requests.iter().find(|p| p.0 == r) {
            Some(&(_, b)) => run.buffers.effective_blocks[b as usize],
            None => NONE,
        }
    }

    /// Takes the errors the run collected since the last call, they came with request `last`
    pub(crate) fn take_errors(&mut self, run: &mut OperationRun, last: Option<u32>) {
        if run.buffers.errors.is_empty() {
            return;
        }
        let bytes = std::mem::take(&mut run.buffers.errors);
        run.buffers.error_count = 0;
        let mut array = Vec::with_capacity(bytes.len() + 2);
        array.push(b'[');
        array.extend_from_slice(bytes.strip_prefix(b",").unwrap_or(&bytes));
        array.push(b']');
        let list: Vec<GraphQLError> = sonic_rs::from_slice(&array).unwrap_or_default();
        let part = last.map_or(NONE, |r| Self::part_of_request(run, r));
        let Some(r) = last.filter(|_| part != NONE) else {
            self.primary_errors.extend(list);
            return;
        };
        self.record_found(&list);
        for error in list {
            let best = (self.pending.iter())
                .filter(|p| Self::waits_for(run, p.at.block, r))
                .filter_map(|p| Some((Self::matched(run, &p.at, &error)?, p.at.block)))
                .max_by_key(|&(matched, b)| (matched, b == part));
            self.waiting.push((best.map_or(part, |(_, b)| b), error));
        }
    }

    /// Part `b` waits for request `r`
    fn waits_for(run: &OperationRun, b: u32, r: u32) -> bool {
        let program = run.program;
        (program.block_requests.iter())
            .any(|p| p.0 == r && run.buffers.effective_blocks[p.1 as usize] == b)
    }

    /// Errors of a request several parts wait for that came in before those parts were known
    /// all went to the request's first part: each now goes to the pending part with most of
    /// its path among the parts that share a request with the one it's in
    fn regroup(&mut self, run: &OperationRun) {
        for (block, error) in self.waiting.iter_mut().chain(&mut self.unplaced) {
            let b = *block;
            let best = (self.pending.iter())
                .filter(|p| p.at.block == b || Self::share_request(run, b, p.at.block))
                .filter_map(|p| Some((Self::matched(run, &p.at, error)?, p.at.block)))
                .max_by_key(|&(matched, o)| (matched, o == b));
            *block = best.map_or(b, |(_, o)| o);
        }
    }

    /// Parts `a` and `b` wait for a request the same
    fn share_request(run: &OperationRun, a: u32, b: u32) -> bool {
        let program = run.program;
        (program.block_requests.iter())
            .filter(|p| run.buffers.effective_blocks[p.1 as usize] == a)
            .any(|p| Self::waits_for(run, b, p.0))
    }

    /// Takes the bodies with `extensions` the run has since the last call, they came with
    /// request `last`
    pub(crate) fn take_extensions(
        &mut self,
        run: &OperationRun,
        last: Option<u32>,
        bodies: &[(bytes::Bytes, u32, u32)],
    ) {
        if bodies.len() <= self.extensions_seen {
            return;
        }
        let part = last.map_or(NONE, |r| Self::part_of_request(run, r));
        self.extensions[slot(part)].extend_from_slice(&bodies[self.extensions_seen..]);
        self.extensions_seen = bodies.len();
    }

    /// Part `p`'s `extensions` member, with its comma
    pub(super) fn write_extensions(&mut self, p: u32, out: &mut Vec<u8>) {
        let bodies = std::mem::take(&mut self.extensions[slot(p)]);
        let Some(merge) = self.merge else { return };
        let merged = merge(&bodies, p == NONE);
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
        for &(r, b) in program.block_requests.iter() {
            deferred[r as usize] = true;
            if !run.is_request_finished(r) {
                busy[slot(run.buffers.effective_blocks[b as usize])] = true;
            }
        }
        busy[0] |= (0..program.requests.len() as u32)
            .any(|r| !deferred[r as usize] && !run.is_request_finished(r));
        busy
    }

    /// The payloads that can go out now, into `out`. True once the last one is out.
    pub(crate) fn step<'p>(
        &mut self,
        run: &mut OperationRun<'p, 'p>,
        mut hooks: Option<Hooks<'_, 'p>>,
        out: &mut Vec<Vec<u8>>,
    ) -> bool {
        let busy = Self::busy(run);
        for (at, busy) in self.ready_at.iter_mut().zip(&busy) {
            if !busy && *at == u64::MAX {
                *at = self.steps;
            }
        }
        self.steps += 1;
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
            if self.pending.is_empty() {
                return true;
            }
        }
        // the parts that got ready first, all of them in one payload
        loop {
            let first = self
                .pending
                .iter()
                .map(|p| self.ready_at[slot(p.at.block)])
                .min();
            let Some(first) = first.filter(|&at| at != u64::MAX) else {
                return false;
            };
            // All answers since the previous payload share one hook pass. If the
            // deadline wins first they share that pass with the timeout instead.
            if !self.waiting.is_empty() {
                let leftovers = self.route(run, Vec::new(), hooks.as_mut());
                if let Some(p) = self
                    .pending
                    .iter_mut()
                    .find(|p| self.ready_at[slot(p.at.block)] == first)
                {
                    p.errors.extend(leftovers);
                }
            }
            let ready: Vec<Pending> = {
                let (ready, waiting) = std::mem::take(&mut self.pending)
                    .into_iter()
                    .partition(|p| self.ready_at[slot(p.at.block)] == first);
                self.pending = waiting;
                ready
            };
            out.push(self.later(run, ready, hooks.as_mut()));
            if self.pending.is_empty() {
                return true;
            }
        }
    }

    /// Gives the parts one written part found their ids, a fragment's objects together
    pub(super) fn announce(&mut self, run: &OperationRun, mut found: Vec<DeferInstance>) {
        found.sort_by_key(|i| i.block);
        let from = self.pending.len();
        for at in found {
            self.pending.push(Pending {
                id: self.next_id,
                at,
                errors: Vec::new(),
            });
            self.next_id += 1;
        }
        if from < self.pending.len() {
            self.regroup(run);
        }
    }

    pub(super) fn primary<'p>(
        &mut self,
        run: &mut OperationRun<'p, 'p>,
        mut hooks: Option<&mut Hooks<'_, 'p>>,
    ) -> Option<Vec<u8>> {
        let mut body = b"{\"data\":".to_vec();
        let mut extensions = Vec::new();
        self.write_extensions(NONE, &mut extensions);
        let mut errors = std::mem::take(&mut self.primary_errors);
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
                .any(|(b, &e)| e == b as u32);
            let (edited, members, patches) = (hooks.primary)(run, errors, members, has_next)?;
            errors = edited;
            self.patches = patches;
            extensions.clear();
            if !members.is_empty() {
                extensions.extend_from_slice(b",\"extensions\":");
                extensions.extend_from_slice(&members);
            }
        }
        let written = primary(run, self.rejected, self.patches.as_ref(), &mut body);
        let nulls = self.null_errors(run, written.nulls, &[&errors], &[]);
        self.record_found(&nulls);
        errors.extend(nulls);
        self.announce(run, written.announced_parts);
        let errors = self.route(run, errors, hooks);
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
        hooks: Option<&mut Hooks<'_, '_>>,
    ) -> Vec<u8> {
        let mut generated = Vec::new();
        let mut owners = Vec::new();
        let from = self.pending.len();
        let mut delivered: Vec<Delivered> = Vec::with_capacity(ready.len());
        let mut datas = std::mem::take(&mut self.datas);
        datas.clear();
        for mut p in ready {
            // A subgraph can report an internal key below a failed object. Cut
            // back to that object before checking which nulls it explains.
            Self::trim_errors(run, &mut p);
            let start = datas.len();
            let path = &mut self.path;
            match part(
                run,
                self.rejected,
                self.patches.as_ref(),
                &self.went_out,
                &p.at,
                path,
                &mut datas,
            ) {
                Ok(written) => {
                    // the parts after it in this payload see what it delivered
                    self.went_out.insert((p.at.block, p.at.first));
                    let nulls = self.null_errors(run, written.nulls, &[&p.errors], &p.at.objects);
                    owners.extend(std::iter::repeat_n(delivered.len(), nulls.len()));
                    generated.extend(nulls);
                    let first_child = self.pending.len();
                    self.announce(run, written.announced_parts);
                    // errors on what a nested part delivers go with that part
                    let mut kept = Vec::new();
                    for mut error in std::mem::take(&mut p.errors) {
                        let floor = Self::matched(run, &p.at, &error).unwrap_or(0);
                        match self.owner(run, &error, first_child, floor) {
                            Some((c, m)) => {
                                truncate_path(&mut error, m);
                                self.pending[c].errors.push(error);
                            }
                            None => kept.push(error),
                        }
                    }
                    p.errors = kept;
                    delivered.push((p, Some(start..datas.len())));
                }
                Err(Failed(found)) => {
                    let nulls = self.null_errors(run, found, &[&p.errors], &p.at.objects);
                    owners.extend(std::iter::repeat_n(delivered.len(), nulls.len()));
                    generated.extend(nulls);
                    delivered.push((p, None));
                }
            }
        }
        self.place_children(run, &mut delivered[0].0.errors);
        if !generated.is_empty() {
            self.record_found(&generated);
            if let Some(hooks) = hooks {
                generated = (hooks.errors)(generated);
            }
            for (error, i) in generated.into_iter().zip(owners) {
                delivered[i].0.errors.push(error);
            }
        }
        for (p, data) in delivered.iter_mut() {
            Self::trim_errors(run, p);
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
                    let data = &datas[data.clone()];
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
                    let written = data.as_ref().map_or(&b"null"[..], |r| &datas[r.clone()]);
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
        let mut blocks: Vec<u32> = delivered.iter().map(|(p, _)| p.at.block).collect();
        blocks.dedup();
        let mut bodies = Vec::new();
        for b in blocks {
            bodies.append(&mut self.extensions[slot(b)]);
        }
        if !bodies.is_empty() {
            self.extensions[slot(delivered[0].0.at.block)] = bodies;
            self.write_extensions(delivered[0].0.at.block, &mut body);
        }
        write_has_next(&mut body, has_next);
        body.push(b'}');
        self.datas = datas;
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
        let mut pending = std::mem::take(&mut self.pending);
        let run = (!self.waiting.is_empty()
            || !self.unplaced.is_empty()
            || pending.iter().any(|p| !p.errors.is_empty()))
        .then(selection);
        let (blocks, mut batch): (Vec<_>, Vec<_>) = self.waiting.drain(..).unzip();
        self.record_found(std::slice::from_ref(&error));
        batch.push(error.clone());
        // the hooks give one error back per error
        let mut batch = on_error(batch).into_iter();
        let incoming = blocks.into_iter().zip(batch.by_ref());
        for (mut block, e) in self.unplaced.drain(..).chain(incoming) {
            let Some(run) = &run else { break };
            while block != NONE && !pending.iter().any(|p| p.at.block == block) {
                block = program.blocks[block as usize].parent;
            }
            let n = (0..pending.len())
                .filter(|&n| pending[n].at.block == block)
                .max_by_key(|&n| (Self::matched(run, &pending[n].at, &e), std::cmp::Reverse(n)))
                .unwrap_or(0);
            pending[n].errors.push(e);
        }
        if let Some(run) = &run {
            for p in &mut pending {
                Self::trim_errors(run, p);
                self.mask(&mut p.errors);
            }
        }
        let mut error = batch.next().unwrap_or(error);
        error.path = None;
        self.mask(std::slice::from_mut(&mut error));
        let error = sonic_rs::to_string(&error).unwrap_or_default();
        let error = error.as_str();
        let mut body = b"{".to_vec();
        match self.format {
            IncrementalFormat::Spec => {
                body.extend_from_slice(b"\"completed\":[");
                for (n, p) in pending.iter().enumerate() {
                    if n > 0 {
                        body.push(b',');
                    }
                    write_id(&mut body, p.id);
                    write_failed(&mut body, &p.errors, error);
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
                    write_failed(&mut body, &p.errors, error);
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
            self.extensions[slot(pending[0].at.block)] = bodies;
            self.write_extensions(pending[0].at.block, &mut body);
        }
        write_has_next(&mut body, false);
        body.push(b'}');
        Some(body)
    }
}
