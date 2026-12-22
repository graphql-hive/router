//! Answers: subgraph bodies merged into the response, failures, and the written response.

use super::*;
use crate::executor::response::storage::TooLarge;
use crate::executor::response::subgraph_response::BodyError;

/// The run's error when the response outgrows the arena's `u32` offsets
const TOO_LARGE: &[u8] =
    br#"{"message":"The response is too large","extensions":{"code":"INTERNAL_SERVER_ERROR"}}"#;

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
    /// the client wants them), see `Completion`; only `TooLarge` adds its own error.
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
        let done = match self.merge_body(i, group, class, body) {
            Ok(done) => done,
            Err(error) => {
                self.request_failed(i);
                match error {
                    BodyError::Malformed => Completion::Invalid,
                    BodyError::TooLarge => {
                        self.error(TOO_LARGE);
                        Completion::TooLarge
                    }
                }
            }
        };
        self.finish_part(i);
        done
    }

    /// Parses `body` and merges its data. Nothing is merged when it fails.
    fn merge_body(
        &mut self,
        i: u32,
        group: Group,
        class: u32,
        body: &Bytes,
    ) -> Result<Completion, BodyError> {
        let program = self.program;
        let parsed = parse_body(
            &mut self.arena,
            &program.classes,
            &program.widths,
            class,
            body,
        )?;
        let parsed = readable_errors(parsed, body).ok_or(BodyError::Malformed)?;
        if matches!(parsed.data, Cell::Missing | Cell::Null) {
            // Without data, the subgraph must supply errors explaining the nulls.
            if parsed.errors_range.is_none() {
                return Err(BodyError::Malformed);
            }
            self.request_failed(i);
        } else {
            self.merge(i, group, parsed.data)?;
        }
        Ok(Completion::Done {
            errors: parsed.errors_range,
            extensions: parsed.extensions_range,
        })
    }

    /// Root fields the router answers itself (introspection), `{"data":{…}}`, put in the
    /// root object before any request
    pub fn answer_root(&mut self, body: Bytes) {
        let program = self.program;
        let data = match parse_body(
            &mut self.arena,
            &program.classes,
            &program.widths,
            program.root_class,
            &body,
        ) {
            Ok(ParsedSubgraphBody {
                data: data @ Cell::Object { .. },
                ..
            }) => data,
            Ok(_) | Err(BodyError::Malformed) => return,
            // too large to keep: its fields are left null, not without an error
            Err(BodyError::TooLarge) => {
                self.error(TOO_LARGE);
                return;
            }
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

    /// Merges `data` of request `i` where it goes. Fails when a copy doesn't fit the arena:
    /// then nothing is written, as every copy is made before the first write.
    fn merge(&mut self, i: u32, group: Group, data: Cell) -> Result<(), TooLarge> {
        let program = self.program;
        let widths = &program.widths[..];
        let r = &program.requests[i as usize];
        let Cell::Object {
            first: data_first, ..
        } = data
        else {
            return Ok(());
        };
        match &r.kind {
            RequestKind::Root => {
                if self.root == Cell::Missing {
                    self.root = data;
                } else if let Some(v) = self.arena.merge(widths, self.root, data) {
                    self.root = v;
                }
            }
            RequestKind::Query(path) => {
                let mut found = std::mem::take(&mut self.buffers.found);
                found.clear();
                self.walk(path, &mut found);
                self.buffers.found = found;
                let (arena, found) = (&mut self.arena, &mut self.buffers.found);
                // one answer for a few places: each one after the first gets its own nested
                // objects when a `@fromContext` request may write under them (see `Entities`),
                // copied after the places
                let places = found.len();
                if program.has_ctx {
                    for _ in 1..places {
                        found.push(arena.deep_copy(widths, data)?);
                    }
                }
                let (targets, copies) = found.split_at(places);
                // without copies every place gets `data` itself
                let sources = std::iter::once(data)
                    .chain(copies.iter().copied())
                    .chain(std::iter::repeat(data));
                for (&target, source) in targets.iter().zip(sources) {
                    let _ = arena.merge(widths, target, source);
                }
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
                let RunBuffers {
                    targets,
                    merged,
                    staged,
                    ..
                } = &mut self.buffers;
                let alias_targets = &targets[i as usize];
                let arena = &mut self.arena;
                // only an alias that copies can fail (`deep_copy` below): its writes are
                // collected in `staged` and made after every copy succeeded
                let defer_writes = aliases.iter().any(|a| a.copy_shared);
                staged.clear();
                for k in 0..copies * n {
                    let (a, alias) = (k % n, &aliases[k % n]);
                    let at = if r.ctx.is_some() {
                        (w0 + k / n) * n + a
                    } else {
                        a
                    };
                    let Some(targets) = alias_targets.get(at) else {
                        continue;
                    };
                    let field = if copies > 1 {
                        k as u32
                    } else {
                        alias.field as u32
                    };
                    let Cell::List { start, len } = arena.cells[(data_first + field) as usize]
                    else {
                        continue;
                    };
                    let width = widths[alias.class as usize];
                    // an item that goes to a few objects (same key) gets its nested objects
                    // copied for all but the first, when later writes under them differ per
                    // place (see `Alias::copy_shared`)
                    merged.clear();
                    if alias.copy_shared {
                        merged.resize(len as usize, false);
                    }
                    for &EntityTarget {
                        object: target,
                        entity: idx,
                    } in targets
                    {
                        if idx >= len {
                            continue;
                        }
                        let mut item = arena.items[(start + idx) as usize];
                        if merged
                            .get_mut(idx as usize)
                            .is_some_and(|merged| std::mem::replace(merged, true))
                        {
                            item = arena.deep_copy(widths, item)?;
                        }
                        let Cell::Object { first, class } = item else {
                            continue;
                        };
                        if class != alias.class || first == target {
                            continue;
                        }
                        if defer_writes {
                            staged.push((width, target, first));
                        } else {
                            arena.merge_object(widths, width, target, first);
                        }
                    }
                }
                for &(width, target, first) in staged.iter() {
                    arena.merge_object(widths, width, target, first);
                }
            }
        }
        Ok(())
    }

    pub(super) fn add_error(&mut self, i: u32, message: &str) {
        let sg = &self.program.requests[i as usize].sg_name;
        if !self.buffers.errors.is_empty() {
            self.buffers.errors.push(b',');
        }
        self.buffers.error_count += 1;
        self.buffers.failed = true;
        self.buffers.errors.extend_from_slice(b"{\"message\":");
        crate::executor::json_writer::json_string(&mut self.buffers.errors, message);
        self.buffers.errors.extend_from_slice(
            b",\"extensions\":{\"code\":\"SUBGRAPH_REQUEST_FAILURE\",\"serviceName\":",
        );
        crate::executor::json_writer::json_string(&mut self.buffers.errors, sg);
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
        if self.root != Cell::Missing {
            return;
        }
        let class = self.program.root_class;
        let width = self.program.widths[class as usize] as usize;
        let Ok(first) = self.arena.object(width) else {
            // `data` is written as null; once, however often this is called
            self.root = Cell::Null;
            self.error(TOO_LARGE);
            return;
        };
        self.root = Cell::Object { class, first };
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
        let nulls = crate::executor::projection::response::response(
            &self, extensions, rejected, patches, &mut out,
        );
        let error_count = self.buffers.error_count + nulls.count;
        self.program
            .output_hint
            .store(out.len() as u32, std::sync::atomic::Ordering::Relaxed);
        self.arena.give_back(self.buffers);
        (out, error_count, nulls.json)
    }
}
