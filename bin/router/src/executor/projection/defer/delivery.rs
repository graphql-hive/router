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
            self.errors[slot(part)].extend(list);
            return;
        };
        // a deferred part's errors cut to what its fragment selects now, while the run is here:
        // `later` does the same, and a timeout (`fail_pending`) has no run to do it with. A
        // request several parts wait for: each error to the one with most of its path
        for mut error in list {
            let best = (self.pending.iter())
                .filter(|p| Self::waits_for(run, p.at.block, r))
                .filter_map(|p| Some((Self::matched(run, &p.at, &error)?, p.at.block)))
                .max_by_key(|&(matched, b)| (matched, b == part));
            let Some((matched, block)) = best else {
                self.errors[slot(part)].push(error);
                continue;
            };
            truncate_path(&mut error, matched);
            self.errors[slot(block)].push(error);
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
        for b in 0..run.program.blocks.len() as u32 {
            if self.errors[slot(b)].is_empty() {
                continue;
            }
            for error in std::mem::take(&mut self.errors[slot(b)]) {
                let best = (self.pending.iter())
                    .filter(|p| p.at.block == b || Self::share_request(run, b, p.at.block))
                    .filter_map(|p| Some((Self::matched(run, &p.at, &error)?, p.at.block)))
                    .max_by_key(|&(matched, o)| (matched, o == b));
                let to = best.map_or(b, |(_, o)| o);
                self.errors[slot(to)].push(error);
            }
        }
    }

    /// Parts `a` and `b` wait for a request the same
    fn share_request(run: &OperationRun, a: u32, b: u32) -> bool {
        let program = run.program;
        (program.block_requests.iter())
            .filter(|p| run.buffers.effective_blocks[p.1 as usize] == a)
            .any(|p| Self::waits_for(run, b, p.0))
    }

    /// Cuts part `part`'s errors to what its fragment selects, by the pending part with most
    /// of the path. Errors no pending part has stay as they are
    fn cut_to_fragment(&self, run: &OperationRun, part: u32, errors: &mut [GraphQLError]) {
        for error in errors {
            let best = (self.pending.iter())
                .filter(|p| p.at.block == part)
                .filter_map(|p| Self::matched(run, &p.at, error))
                .max();
            if let Some(matched) = best {
                truncate_path(error, matched);
            }
        }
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
        // errors that came in before these parts were known didn't get cut in `take_errors`
        for n in from..self.pending.len() {
            let b = self.pending[n].at.block;
            let seen = n > from && self.pending[n - 1].at.block == b;
            if seen || self.errors[slot(b)].is_empty() {
                continue;
            }
            let mut errors = std::mem::take(&mut self.errors[slot(b)]);
            self.cut_to_fragment(run, b, &mut errors);
            self.errors[slot(b)] = errors;
        }
    }

    pub(super) fn primary<'p>(
        &mut self,
        run: &mut OperationRun<'p, 'p>,
        hooks: Option<&mut Hooks<'_, 'p>>,
    ) -> Option<Vec<u8>> {
        let mut body = b"{\"data\":".to_vec();
        let mut extensions = Vec::new();
        self.write_extensions(NONE, &mut extensions);
        let errors = std::mem::take(&mut self.errors[0]);
        let Some(hooks) = hooks else {
            let written = primary(run, self.rejected, None, &mut body);
            let nulls = self.null_errors(run, written.nulls, &[&errors], &[]);
            self.announce(run, written.announced_parts);
            let mut errors = errors;
            errors.append(&mut self.orphans(run));
            let mut errors = self.route(run, errors);
            errors.extend(nulls);
            self.record_found(&errors);
            return Some(self.finish_primary(run, body, errors, &extensions));
        };
        // the hooks run before the part is written, so what they change in the data is
        // written once. They get all of the primary fetches' errors, those a later part's fields
        // cover more of too
        let (later, own) = Self::split_own(run, errors);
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
        // recorded as found, before the hooks change them
        self.record_found(&own);
        let mut errors = own;
        errors.extend(later);
        let (errors, members, patches) = (hooks.primary)(run, errors, members, has_next)?;
        // what they left: the ones a later part covers more of (one they added too) go with
        // that part, only the rest count for this part's status
        let (later, own) = Self::split_own(run, errors);
        let mut errors = (hooks.own)(own);
        self.patches = patches;
        let written = primary(run, self.rejected, self.patches.as_ref(), &mut body);
        let nulls = self.null_errors(run, written.nulls, &[&errors, &later], &[]);
        self.announce(run, written.announced_parts);
        // a later part's error whose object a plugin nulled stays here, like errors under a
        // null do. Those and null errors didn't go through the hooks: `on_graphql_error` then
        let mut later = later;
        later.append(&mut self.orphans(run));
        let mut left = self.route(run, later);
        left.extend(nulls);
        if !left.is_empty() {
            self.record_found(&left);
            errors.extend((hooks.errors)(left));
        }
        extensions.clear();
        if !members.is_empty() {
            extensions.extend_from_slice(b",\"extensions\":");
            extensions.extend_from_slice(&members);
        }
        Some(self.finish_primary(run, body, errors, &extensions))
    }

    /// `errors` as (a later part's, the primary part's own): the ones a later part's fields cover
    /// more of go with that part, the rest cut to the primary part's selection
    fn split_own(
        run: &OperationRun,
        errors: Vec<GraphQLError>,
    ) -> (Vec<GraphQLError>, Vec<GraphQLError>) {
        let (later, mut own): (Vec<_>, Vec<_>) = errors
            .into_iter()
            .partition(|error| Self::later_part_has(run, error));
        for error in &mut own {
            let floor = error_path(error).map_or(0, |path| {
                Self::matched_len(run, run.program.root_layout, NONE, path)
            });
            truncate_path(error, floor);
        }
        (later, own)
    }

    /// The primary part's payload after its `data`, its `errors` recorded already
    pub(super) fn finish_primary(
        &mut self,
        run: &OperationRun,
        mut body: Vec<u8>,
        mut errors: Vec<GraphQLError>,
        extensions: &[u8],
    ) -> Vec<u8> {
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
        // errors from the fetches of these parts: to the one with most of the path, else the
        // first of its fragment
        let mut ready = ready;
        for n in 0..ready.len() {
            let b = ready[n].at.block;
            for mut error in std::mem::take(&mut self.errors[slot(b)]) {
                let mut best = (n, 0usize);
                for (m, p) in ready.iter().enumerate().skip(n) {
                    if p.at.block != b {
                        continue;
                    }
                    if let Some(matched) = Self::matched(run, &p.at, &error) {
                        if matched > best.1 {
                            best = (m, matched);
                        }
                    }
                }
                truncate_path(&mut error, best.1);
                ready[best.0].errors.push(error);
            }
        }
        let from = self.pending.len();
        let mut delivered: Vec<Delivered> = Vec::with_capacity(ready.len());
        let mut datas = std::mem::take(&mut self.datas);
        datas.clear();
        for mut p in ready {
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
                    p.errors.extend(nulls);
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
                    p.errors.extend(nulls);
                    delivered.push((p, None));
                }
            }
        }
        if let Some((p, _)) = delivered.first_mut() {
            for mut error in self.orphans(run) {
                let matched = Self::matched(run, &p.at, &error).unwrap_or(0);
                truncate_path(&mut error, matched);
                p.errors.push(error);
            }
        }
        for (p, _) in delivered.iter() {
            self.record_found(&p.errors);
        }
        if let Some(hooks) = hooks {
            // one `on_graphql_error` pass for the whole payload, so its status carries from one
            // error to the next as for any response's errors. It gives back one per error
            let lens: Vec<usize> = delivered.iter().map(|(p, _)| p.errors.len()).collect();
            let all: Vec<GraphQLError> = delivered
                .iter_mut()
                .flat_map(|(p, _)| std::mem::take(&mut p.errors))
                .collect();
            if !all.is_empty() {
                let mut all = (hooks.errors)(all).into_iter();
                for ((p, _), n) in delivered.iter_mut().zip(lens) {
                    p.errors = all.by_ref().take(n).collect();
                }
            }
        }
        for (p, data) in delivered.iter_mut() {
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
    /// with `error`, a JSON object, after the errors already in for it. Each goes with the
    /// part of its fragment with the most of its path (the first part when its fragment has
    /// none), its path kept when it's under that part (`take_errors` cut it to the
    /// selection), else cut to what they share. `on_error` is the plugins'
    /// `on_graphql_error`, before masking: one call for all of it, `error` last.
    pub(crate) fn fail_pending(
        &mut self,
        program: &ExecutionProgram,
        error: GraphQLError,
        on_error: &mut dyn FnMut(Vec<GraphQLError>) -> Vec<GraphQLError>,
    ) -> Option<Vec<u8>> {
        if self.pending.is_empty() {
            return None;
        }
        let mut pending = std::mem::take(&mut self.pending);
        let paths: Vec<Vec<_>> = pending.iter().map(|p| p.at.path_values()).collect();
        for b in 0..self.errors.len() {
            for mut e in std::mem::take(&mut self.errors[b]) {
                let path = error_path(&e).unwrap_or_default();
                let shared = |n: usize| {
                    let own = &paths[n];
                    let same = own.iter().zip(path).take_while(|(a, b)| a == b).count();
                    if same == own.len() {
                        path.len()
                    } else {
                        same
                    }
                };
                let best = (0..pending.len())
                    .filter(|&n| slot(pending[n].at.block) == b)
                    .max_by_key(|&n| (shared(n), std::cmp::Reverse(n)));
                let n = best.unwrap_or(0);
                let keep = shared(n);
                truncate_path(&mut e, keep);
                pending[n].errors.push(e);
            }
        }
        // one batch through the hooks, so the status one sets carries to the next
        let mut batch = Vec::new();
        let mut counts = Vec::with_capacity(pending.len());
        for p in &mut pending {
            self.record_found(&p.errors);
            counts.push(p.errors.len());
            batch.append(&mut p.errors);
        }
        self.record_found(std::slice::from_ref(&error));
        batch.push(error.clone());
        // the hooks give one error back per error
        let mut batch = on_error(batch).into_iter();
        for (p, count) in pending.iter_mut().zip(counts) {
            p.errors = batch.by_ref().take(count).collect();
            self.mask(&mut p.errors);
        }
        let mut error = batch.next().unwrap_or(error);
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
