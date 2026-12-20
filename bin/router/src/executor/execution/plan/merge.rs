//! Answers: subgraph bodies merged into the response, failures, and the written response.

use super::*;

#[inline]
pub(crate) fn write_cell_raw(arena: &Arena, cell: Cell, out: &mut Vec<u8>) {
    match cell {
        Cell::Missing | Cell::Null => out.extend_from_slice(b"null"),
        Cell::True => out.extend_from_slice(b"true"),
        Cell::False => out.extend_from_slice(b"false"),
        Cell::Raw(span) => crate::executor::projection::response::put(out, arena.json(span)),
        // a list of scalars, or a custom scalar that's an array
        Cell::List { start, len } => {
            out.push(b'[');
            for i in 0..len {
                if i > 0 {
                    out.push(b',');
                }
                write_cell_raw(arena, arena.items[(start + i) as usize], out);
            }
            out.push(b']');
        }
        // objects in a key are written by their fields, see `write_rep_value`
        Cell::Object { .. } => out.extend_from_slice(b"null"),
    }
}

impl<'p, 's> OperationRun<'p, 's> {
    /// Hands back the body of request `i`. Its errors are the caller's to add (it knows how
    /// the client wants them), see `Completion`.
    pub fn complete(&mut self, ticket: Ticket, body: Bytes) -> Completion {
        self.complete_ref(ticket, &body)
    }

    // The driver still needs the bytes for errors, cost and extensions. Only
    // the arena needs another owner of the response.
    pub(super) fn complete_ref(&mut self, ticket: Ticket, body: &Bytes) -> Completion {
        let program = self.program;
        let (i, group) = self.part_of(ticket);
        let r = &program.requests[i as usize];
        let class = match &r.ctx {
            Some(ctx) if group.has_copies() => ctx.class,
            _ => r.class,
        };
        let done = match parse_body(
            &mut self.arena,
            &program.classes,
            &program.widths,
            class,
            body,
        )
        .and_then(|parsed| readable_errors(parsed, body))
        {
            // no data and no errors isn't a GraphQL response
            Some(parsed)
                if parsed.errors_range.is_none()
                    && matches!(parsed.data, Cell::Missing | Cell::Null) =>
            {
                Completion::Invalid
            }
            Some(parsed) => {
                // no data at all: the subgraph's errors say why, the nulls it leaves are theirs
                if matches!(parsed.data, Cell::Missing | Cell::Null) {
                    self.request_failed(i);
                }
                self.merge(i, group, parsed.data);
                Completion::Done {
                    errors: parsed.errors_range,
                    extensions: parsed.extensions_range,
                }
            }
            None => Completion::Invalid,
        };
        if matches!(done, Completion::Invalid) {
            self.request_failed(i);
        }
        self.finish_part(i);
        done
    }

    /// Root fields the router answers itself (introspection), `{"data":{…}}`, put in the
    /// root object before any request
    pub fn answer_root(&mut self, body: Bytes) {
        let program = self.program;
        let parsed = parse_body(
            &mut self.arena,
            &program.classes,
            &program.widths,
            program.root_class,
            &body,
        );
        let Some(data) = parsed
            .map(|p| p.data)
            .filter(|d| matches!(d, Cell::Object { .. }))
        else {
            return;
        };
        self.root = match self.root {
            Cell::Missing => data,
            root => self
                .arena
                .merge(&program.widths, root, data)
                .unwrap_or(root),
        };
    }

    /// Request `ticket` failed without a body.
    pub fn fail(&mut self, ticket: Ticket, message: &str) {
        let (i, _) = self.part_of(ticket);
        self.add_error(i, message);
        self.request_failed(i);
        self.finish_part(i);
    }

    /// Request `ticket` failed with this error, a JSON object the caller wrote.
    pub fn fail_with(&mut self, ticket: Ticket, error: &[u8]) {
        let (i, _) = self.part_of(ticket);
        self.error(error);
        self.request_failed(i);
        self.finish_part(i);
    }

    /// Adds an error, a JSON object the caller wrote.
    pub fn error(&mut self, error: &[u8]) {
        if !self.buffers.errors.is_empty() {
            self.buffers.errors.push(b',');
        }
        self.buffers.errors.extend_from_slice(error);
        self.buffers.error_count += 1;
        self.buffers.failed = true;
    }

    pub(super) fn merge(&mut self, i: u32, group: Group, data: Cell) {
        let program = self.program;
        let r = &program.requests[i as usize];
        let Cell::Object {
            first: data_first, ..
        } = data
        else {
            return;
        };
        match &r.kind {
            RequestKind::Root => {
                if self.root == Cell::Missing {
                    self.root = data;
                } else if let Some(v) = self.arena.merge(&program.widths, self.root, data) {
                    self.root = v;
                }
            }
            RequestKind::Query(path) => {
                let mut found = std::mem::take(&mut self.buffers.found);
                found.clear();
                self.walk(path, &mut found);
                // one answer for a few places: each one after the first gets its own nested
                // objects when a `@fromContext` request may write under them (see `Entities`)
                let has_ctx = found.len() > 1 && program.requests.iter().any(|r| r.ctx.is_some());
                for (n, &cell) in found.iter().enumerate() {
                    let data = if has_ctx && n > 0 {
                        self.arena.deep_copy(&program.widths, data)
                    } else {
                        data
                    };
                    let _ = self.arena.merge(&program.widths, cell, data);
                }
                self.buffers.found = found;
            }
            RequestKind::Entities(aliases) => {
                // with @fromContext values the targets are per wave and alias, see
                // `prepare_parts`
                let n = aliases.len();
                let (w0, copies) = match r.ctx {
                    Some(_) if group.has_copies() => (group.first_wave(), GROUP_WAVES),
                    Some(_) => (group.first_wave(), 1),
                    None => (0, 1),
                };
                for k in 0..copies * n {
                    let (a, alias) = (k % n, &aliases[k % n]);
                    let at = if r.ctx.is_some() {
                        (w0 + k / n) * n + a
                    } else {
                        a
                    };
                    let Some(targets) = self.buffers.targets[i as usize].get(at) else {
                        continue;
                    };
                    let field = if copies > 1 {
                        k as u32
                    } else {
                        alias.field as u32
                    };
                    let list = self.arena.cells[(data_first + field) as usize];
                    let Cell::List { start, len } = list else {
                        continue;
                    };
                    let width = program.widths[alias.class as usize];
                    // an item that goes to a few objects (same key) gets its nested objects
                    // copied for all but the first, when later writes under them differ per
                    // place (see `Alias::copy_shared`)
                    let mut seen = if alias.copy_shared {
                        vec![false; len as usize]
                    } else {
                        Vec::new()
                    };
                    for &(target, idx) in targets {
                        if idx >= len {
                            continue;
                        }
                        let mut item = self.arena.items[(start + idx) as usize];
                        if let Some(seen) = seen.get_mut(idx as usize) {
                            if std::mem::replace(seen, true) {
                                item = self.arena.deep_copy(&program.widths, item);
                            }
                        }
                        if let Cell::Object { first, class } = item {
                            if class == alias.class && first != target {
                                self.arena
                                    .merge_object(&program.widths, width, target, first);
                            }
                        }
                    }
                }
            }
        }
    }

    pub(super) fn add_error(&mut self, i: u32, message: &str) {
        let sg = &self.program.requests[i as usize].sg_name;
        if !self.buffers.errors.is_empty() {
            self.buffers.errors.push(b',');
        }
        self.buffers.error_count += 1;
        self.buffers.failed = true;
        self.buffers.errors.extend_from_slice(b"{\"message\":");
        crate::fast_exec::program::json_string(&mut self.buffers.errors, message);
        self.buffers.errors.extend_from_slice(
            b",\"extensions\":{\"code\":\"SUBGRAPH_REQUEST_FAILURE\",\"serviceName\":",
        );
        crate::fast_exec::program::json_string(&mut self.buffers.errors, sg);
        self.buffers.errors.extend_from_slice(b"}}");
    }

    /// Writes the client response and gives the arena back.
    /// The client response, and how many errors it has.
    pub fn finish(self) -> (Vec<u8>, usize) {
        self.finish_with(&[])
    }

    /// `finish` with the response's `extensions`, a JSON object (none when empty).
    pub fn finish_with(self, extensions: &[u8]) -> (Vec<u8>, usize) {
        let (out, error_count, _) = self.finish_masked(extensions, None, None);
        (out, error_count)
    }

    /// No root data: the root fields are written as missing (null, or nothing when skipped)
    pub(crate) fn ensure_root(&mut self) {
        if !matches!(self.root, Cell::Object { .. }) {
            let class = self.program.root_class;
            let first = self
                .arena
                .object(self.program.widths[class as usize] as usize);
            self.root = Cell::Object { class, first };
        }
    }

    /// `finish_with`, with the fields `rejected` marks written as null. Also gives the errors
    /// of the nulls the writer found (JSON objects, commas between them).
    pub(crate) fn finish_masked(
        mut self,
        extensions: &[u8],
        rejected: Option<&crate::pipeline::trie::Trie>,
        patches: Option<&crate::executor::projection::response::Patch>,
    ) -> (Vec<u8>, usize, Vec<u8>) {
        let hint = self
            .program
            .output_hint
            .load(std::sync::atomic::Ordering::Relaxed) as usize;
        // slack for the writer's word copies past the end, so the last one doesn't double it
        let mut out = Vec::with_capacity(hint + 64);
        self.ensure_root();
        let (error_count, nulls) = crate::executor::projection::response::response(
            &self, extensions, rejected, patches, &mut out,
        );
        self.program
            .output_hint
            .store(out.len() as u32, std::sync::atomic::Ordering::Relaxed);
        let mut arena = std::mem::take(&mut self.arena);
        arena.run = std::mem::take(&mut self.buffers);
        arena.give_back();
        (out, error_count, nulls)
    }
}
