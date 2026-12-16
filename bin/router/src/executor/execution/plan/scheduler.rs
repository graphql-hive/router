//! Which requests are ready to send, and what finishing one unblocks.

use super::*;

impl<'p, 's> OperationRun<'p, 's> {
    /// The requests not finished yet. With nothing in flight and nothing ready they never
    /// will be: a program whose dependencies don't add up (a cycle, a count that's off)
    pub(crate) fn unfinished_requests(&self) -> Vec<u32> {
        (0..self.buffers.state.len() as u32)
            .filter(|&i| !self.is_request_finished(i))
            .collect()
    }

    /// Request `i` is done: answered, failed or skipped
    pub(crate) fn is_request_finished(&self, i: u32) -> bool {
        matches!(
            self.buffers.state[i as usize],
            RequestState::Done | RequestState::Skipped
        )
    }

    pub(crate) fn conditions_met(&self, when: &RunConditions) -> bool {
        match when {
            None => true,
            Some(ids) => ids.iter().any(|&c| self.buffers.cond_ok[c as usize]),
        }
    }

    pub fn is_done(&self) -> bool {
        self.remaining_requests == 0
    }

    /// The requests that can go now, with their bodies. Requests with nothing to send are
    /// finished on the spot (and may make more ready).
    pub fn prepare_ready_requests(&mut self, out: &mut Vec<PreparedRequest>) {
        self.prepare_ready_requests_with(out, None)
    }

    /// Same, with the fields authorization or a plugin nulls, for where a mutation stops
    pub(crate) fn prepare_ready_requests_with(
        &mut self,
        out: &mut Vec<PreparedRequest>,
        rejected: Option<&crate::pipeline::trie::Trie>,
    ) {
        let mut i = 0;
        while i < self.buffers.state.len() {
            if self.buffers.state[i] != RequestState::Waiting || self.buffers.waiting_on[i] != 0 {
                i += 1;
                continue;
            }
            // a mutation stops at the field that made `data` null: the rest never run
            let next_field = self.program.mutation
                && !self.program.requests[i].root_cells.is_empty()
                && !self.program.requests[i].deps.is_empty();
            if next_field && !self.buffers.stopped {
                // the fields so far are final once everything not after this one is in
                if self.others_pending(i) {
                    i += 1;
                    continue;
                }
                if self.data_is_null(rejected) {
                    tracing::debug!(
                        target: crate::telemetry::logging::targets::GRAPHQL_EXECUTION,
                        "a mutation field made `data` null, the fields after it don't run",
                    );
                    self.buffers.stopped = true;
                }
            }
            if !self.buffers.stopped && self.in_parts(i) {
                if self.prepare_parts(i as u32, out) {
                    self.buffers.state[i] = RequestState::Sent;
                    i += 1;
                } else {
                    self.finish_request(i as u32);
                    i = 0;
                }
                continue;
            }
            let body = if self.buffers.stopped {
                None
            } else {
                self.prepare(i as u32)
            };
            match body {
                Some(body) => {
                    self.buffers.state[i] = RequestState::Sent;
                    out.push(PreparedRequest {
                        ticket: Ticket(i as u32),
                        body,
                    });
                    i += 1;
                }
                None => {
                    // finishing it can make an earlier one ready: look again from the start
                    self.finish_request(i as u32);
                    i = 0;
                }
            }
        }
    }

    /// Whether a request that doesn't wait on `i` (even through others) isn't finished yet.
    /// ponytail: a fixpoint over the requests per mutation field, fine for mutation sizes
    pub(super) fn others_pending(&self, i: usize) -> bool {
        let requests = &self.program.requests;
        let mut after = vec![false; requests.len()];
        after[i] = true;
        let mut changed = true;
        while changed {
            changed = false;
            for (j, r) in requests.iter().enumerate() {
                if !after[j] && r.deps.iter().any(|&d| after[d as usize]) {
                    after[j] = true;
                    changed = true;
                }
            }
        }
        (0..requests.len()).any(|j| {
            !after[j]
                && matches!(
                    self.buffers.state[j],
                    RequestState::Waiting | RequestState::Sent
                )
        })
    }

    /// Whether the mutation fields done so far make `data` null
    pub(super) fn data_is_null(&self, rejected: Option<&crate::pipeline::trie::Trie>) -> bool {
        // a null with no error is a subgraph breaking its schema, not a failed field: the
        // fields after it still run. `failed`, not `errors`: `@defer` takes the errors as it
        // sends them, before the next mutation field is ready
        if !self.program.mutation || !(self.buffers.failed || self.buffers.errors_before) {
            return false;
        }
        let done = |cell: u16| {
            self.program.requests.iter().enumerate().any(|(j, r)| {
                self.buffers.state[j] == RequestState::Done && r.root_cells.contains(&cell)
            })
        };
        crate::executor::projection::response::root_is_null(self, rejected, done)
    }

    pub(super) fn finish_request(&mut self, i: u32) {
        let state = &mut self.buffers.state[i as usize];
        *state = if *state == RequestState::Sent {
            RequestState::Done
        } else {
            RequestState::Skipped
        };
        self.remaining_requests -= 1;
        for &j in self.program.requests[i as usize].dependents.iter() {
            self.buffers.waiting_on[j as usize] -= 1;
        }
    }

    /// The objects entity request `i` was sent for (where their cells start)
    pub(crate) fn target_objects(&self, i: u32) -> impl Iterator<Item = u32> + '_ {
        self.buffers
            .targets
            .get(i as usize)
            .into_iter()
            .flatten()
            .flatten()
            .map(|t| t.0)
    }

    /// Request `i` failed, or sent an error the router couldn't place
    pub(crate) fn request_failed(&mut self, i: u32) {
        if !self.buffers.failed_requests.contains(&i) {
            self.buffers.failed_requests.push(i);
        }
    }

    /// The request a `PreparedRequest::ticket` is for. Requests sent in parts (one per
    /// group of @fromContext values) get one ticket per part.
    pub fn request_of(&self, ticket: Ticket) -> u32 {
        self.part_of(ticket).0
    }

    pub(super) fn part_of(&self, Ticket(ticket): Ticket) -> (u32, Group) {
        let n = self.program.requests.len() as u32;
        if ticket < n {
            return (ticket, Group::default());
        }
        self.buffers.parts[(ticket - n) as usize]
    }
}
