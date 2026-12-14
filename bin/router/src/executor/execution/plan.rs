//! Running a program for one client request. Synchronous: the caller sends the requests
//! `prepare_ready_requests` gives it and hands each body back to `complete`, so the same code
//! runs under the router's transport, in benches and in tests. `execute_query_plan` is that
//! transport.

use std::collections::HashMap;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;

use crate::query_planner::planner::lex::FxMap;
use crate::query_planner::planner::schema::{Schema, TypeId, NONE};
use bytes::Bytes;
use futures::stream::BoxStream;
use futures::stream::{FuturesUnordered, StreamExt};
use http::HeaderMap;
use http::StatusCode;
use serde::Serialize;
use sonic_rs::JsonValueTrait;
use tracing::{error, Instrument};

use crate::executor::execution::client_request_details::{ClientRequestDetails, OperationDetails};
use crate::executor::execution::demand_control::{
    estimate_actual_response_shape_cost_with_compiled_plan,
    estimate_actual_subgraph_response_cost_with_compiled_plan, CompiledActualCostPlan,
    DemandControlExecutionContext,
};
use crate::executor::execution::error::{IntoPlanExecutionError, LazyPlanContext};
use crate::executor::execution::error_masking::ErrorMaskingRuntime;
use crate::executor::executors::common::{
    body_query, ConnectionFingerprint, SubgraphExecutionRequest,
};
use crate::executor::executors::error::SubgraphExecutorError;
use crate::executor::extensions::aggregator::{apply_subgraph_extensions, ExtensionsAggregator};
use crate::executor::extensions::plan::ExtensionsPlan;
use crate::executor::headers::cache_control;
use crate::executor::headers::request::modify_subgraph_request_headers;
use crate::executor::headers::response::{
    apply_subgraph_response_headers, ResponseHeaderAggregator, ResponseHeaderSink,
};
use crate::executor::plugin_context::PluginRequestState;
use crate::executor::projection::defer::{Hooks, Incremental, IncrementalFormat};
use crate::executor::projection::request::mix_cell;
use crate::executor::response::graphql_error::GraphQLError;
use crate::executor::response::graphql_error::{GraphQLErrorPath, GraphQLErrorPathSegment};
use crate::executor::response::storage::{Arena, Cell};
use crate::executor::response::subgraph_response::ParsedSubgraphBody;
use crate::executor::response::subgraph_response::SubgraphResponse;
use crate::executor::response::subgraph_response::{self as parse, parse_body};
use crate::executor::response::value::Value;
use crate::fast_exec::program::{
    Alias, CtxVar, ExecutionProgram, Path, RequestKind, RunConditions, Step, TypeSplit, DEFER_ATOM,
    GROUP_WAVES, NO_CLASS, NO_FIELD, NO_SET,
};
use crate::pipeline::error::PipelineError;
use crate::query_planner::fast::PlannerSchemas;
use crate::query_planner::planner::plan_nodes::hash_minified_query;
use crate::schema_state::SelectedSupergraph;
use crate::shared_state::RouterSharedState;
use crate::telemetry::logging::{summary, targets};
use crate::telemetry::traces::spans::graphql::{
    GraphQLOperationSpan, GraphQLSpanOperationIdentity, GraphQLSubgraphOperationSpan,
};

pub type VariablesMap = HashMap<String, sonic_rs::Value>;

#[derive(Clone, Debug, Default)]
pub struct CoerceVariablesPayload {
    pub variables_map: Option<VariablesMap>,
}

impl CoerceVariablesPayload {
    /// All coerced variables, including any defaults applied during coercion.
    pub fn variables(&self) -> Option<&VariablesMap> {
        self.variables_map.as_ref()
    }

    /// The coerced value of `name`, including any default applied during coercion.
    pub fn variable(&self, name: &str) -> Option<&sonic_rs::Value> {
        self.variables().and_then(|vars| vars.get(name))
    }

    pub fn variable_equals_true(&self, name: &str) -> bool {
        self.variable(name)
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
    }
}

pub struct PlanSubscriptionOutput {
    pub body: BoxStream<'static, Vec<u8>>,
    pub error_count: usize,
}

pub enum QueryPlanExecutionResult {
    Single(PlanExecutionOutput),
    Stream(PlanSubscriptionOutput),
    /// An incremental (`@defer`) response, the primary part first.
    Parts(PlanPartsOutput),
}

/// An incremental response: its first part, already run, and the parts after it. `error_count`
/// adds up the errors of the parts as they go out.
pub struct PlanPartsOutput {
    pub head: PartsHead,
    pub rest: BoxStream<'static, Vec<u8>>,
    pub error_count: Arc<AtomicUsize>,
}

/// The first item of an incremental response: the primary part, a plugin's response or a
/// failure.
#[derive(Default)]
pub struct PartsHead {
    pub body: Vec<u8>,
    /// The status of the response head. `on_graphql_error` can change it for the primary part,
    /// like for a regular response. Later parts can't, the head is out by then.
    pub status: StatusCode,
    /// The body is a plugin's answer from `on_execute`, not a part. It goes out as a regular
    /// response, the way it would without `@defer`.
    pub plugin_response: bool,
}

#[derive(Default)]
pub struct PlanExecutionOutput {
    pub body: Vec<u8>,
    pub error_count: usize,
    pub status_code: StatusCode,
}

#[derive(Serialize)]
pub struct FailedExecutionResult {
    pub errors: Vec<GraphQLError>,
}

impl FailedExecutionResult {
    pub fn serialize(&self) -> Vec<u8> {
        sonic_rs::to_vec(&self).unwrap_or_else(|err| {
            // should never happen. result should always serialize - but hey, no unwraps
            error!(target: targets::CORE, error = ?err, "Failed to serialize pipeline error to response");

            sonic_rs::to_vec(&FailedExecutionResult {
                errors: vec![GraphQLError::from_message_and_code(
                    "Failed to serialize error response",
                    "INTERNAL_SERVER_ERROR",
                )],
            })
            .unwrap()
        })
    }
}

// ---- running a program ----------------------------------------------------------------------

/// Which waves a request part's aliases are for: one, or copies for several starting at it
#[derive(Clone, Copy, Default)]
struct Group(u32);

impl Group {
    const COPIES: u32 = 1 << 31;

    fn single(wave: usize) -> Self {
        Group(wave as u32)
    }
    fn copies(first_wave: usize) -> Self {
        Group(first_wave as u32 | Self::COPIES)
    }
    fn has_copies(self) -> bool {
        self.0 & Self::COPIES != 0
    }
    fn first_wave(self) -> usize {
        (self.0 & !Self::COPIES) as usize
    }
}

/// What a sent request answers to: a request, or one part of a request sent in parts (one per
/// group of @fromContext values), see `OperationRun::request_of`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ticket(u32);

impl Ticket {
    /// Tickets of a run count up from 0: a table can be keyed by them
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

/// One group of @fromContext values of a request sent in parts
#[derive(Default)]
struct Part {
    /// `,"name":value` per variable
    values: Vec<u8>,
    /// where each value is in `values`
    spans: Vec<(u32, u32)>,
    /// its entities' type, when `CtxReq::by_type` splits them by it
    rep: u32,
    /// the representations, comma-separated
    reps: Vec<u8>,
    count: u32,
    seen: FxMap<u64, u32>,
    /// (target block, entity index)
    targets: Vec<(u32, u32)>,
}

/// A subgraph request to send
pub struct PreparedRequest {
    pub ticket: Ticket,
    pub body: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestState {
    Waiting,
    Sent,
    Done,
    /// Finished without being sent: its condition was off, or nothing to send
    Skipped,
}

/// A segment of a response path
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathSeg<'a> {
    Key(&'a str),
    Index(usize),
}

/// What a subgraph body turned out to be
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Completion {
    /// Read and merged; where its `errors` and `extensions` are in the body
    Done {
        errors: Option<(u32, u32)>,
        extensions: Option<(u32, u32)>,
    },
    /// Not JSON, or neither data nor errors: nothing merged
    Invalid,
}

pub struct OperationRun<'p, 's> {
    pub(crate) program: &'p ExecutionProgram,
    pub(crate) schema: &'p Schema<'s>,
    pub(crate) arena: Arena,
    /// Client variables JSON
    variables: &'p [u8],
    pub(crate) root: Cell,
    remaining_requests: usize,
    /// Everything else a run needs, kept with the pooled arena so a run allocates nothing
    pub(crate) buffers: RunBuffers,
}

/// The per-run buffers, pooled with the arena.
#[derive(Default)]
pub struct RunBuffers {
    /// Where each variable's value is in the client's variables
    var_spans: Vec<Option<(u32, u32)>>,
    values: Vec<bool>,
    pub(crate) cond_ok: Vec<bool>,
    /// `@defer` only: per condition, whether its variables hold (blocks left out)
    pub(crate) cond_vars: Vec<bool>,
    /// `@defer` only: per block, the part its fields go out in (itself, or for a block not
    /// deferred its parent's, `NONE` for the primary part)
    pub(crate) effective_blocks: Vec<u32>,
    state: Vec<RequestState>,
    /// A mutation field made `data` null, nothing more is sent
    stopped: bool,
    /// unfinished dependencies per request
    waiting_on: Vec<u32>,
    /// entity targets of each sent request: per alias (target block, entity index)
    targets: Vec<Vec<Vec<(u32, u32)>>>,
    /// Errors so far, as JSON array elements separated by commas
    pub(crate) errors: Vec<u8>,
    /// How many errors `errors` has
    pub(crate) error_count: usize,
    /// Something failed in this run, even when `@defer` already sent its errors
    pub(crate) failed: bool,
    /// Requests that failed, or sent errors the router couldn't place: the nulls under them
    /// are theirs, they get no error of their own
    pub(crate) failed_requests: Vec<u32>,
    pub(crate) seen: FxMap<u64, u32>,
    /// Entity reuse: source objects by representation fingerprint, (source << 32) | first
    pub(crate) sources: FxMap<u64, u64>,
    pub(crate) reuse_found: Vec<Cell>,
    /// Requests sent in parts (one per group of @fromContext values): (request, group) of
    /// each ticket past the requests, see `request_of`
    parts: Vec<(u32, Group)>,
    /// parts not back yet, per request
    parts_left: Vec<u32>,
    pub(crate) found: Vec<Cell>,
    frontier: Vec<Cell>,
    next: Vec<Cell>,
}

impl RunBuffers {
    pub fn clear(&mut self) {
        self.var_spans.clear();
        self.values.clear();
        self.cond_ok.clear();
        self.cond_vars.clear();
        self.effective_blocks.clear();
        self.state.clear();
        self.stopped = false;
        self.waiting_on.clear();
        for t in &mut self.targets {
            t.clear();
        }
        self.errors.clear();
        self.error_count = 0;
        self.failed = false;
        self.failed_requests.clear();
        self.seen.clear();
        self.parts.clear();
        self.parts_left.clear();
        self.found.clear();
        self.frontier.clear();
        self.next.clear();
    }

    pub fn estimated_retained_bytes(&self) -> usize {
        self.errors.capacity()
            + (self.found.capacity() + self.frontier.capacity() + self.next.capacity()) * 16
    }
}

impl<'p, 's> OperationRun<'p, 's> {
    /// An empty run to leave in this one's place while plugins have it. Allocates nothing.
    pub(crate) fn empty_placeholder(&self) -> Self {
        OperationRun {
            program: self.program,
            schema: self.schema,
            arena: Arena::default(),
            variables: self.variables,
            root: Cell::Missing,
            remaining_requests: 0,
            buffers: RunBuffers::default(),
        }
    }

    /// `variables`: the client's `variables` JSON object (or empty).
    pub fn new(program: &'p ExecutionProgram, schema: &'p Schema<'s>, variables: &'p [u8]) -> Self {
        let n = program.requests.len();
        let mut arena = Arena::take();
        let mut s = std::mem::take(&mut arena.run);
        arena.guesses.resize(
            program.guesses as usize,
            crate::executor::response::storage::NO_GUESS,
        );
        s.var_spans.resize(program.vars.len(), None);
        s.cond_ok.resize(program.conds.len(), true);
        s.state.resize(n, RequestState::Waiting);
        s.parts_left.resize(n, 1);
        s.waiting_on
            .extend(program.requests.iter().map(|r| r.deps.len() as u32));
        if s.targets.len() < n {
            s.targets.resize_with(n, Vec::new);
        }
        let mut run = OperationRun {
            program,
            schema,
            arena,
            variables,
            root: Cell::Missing,
            remaining_requests: n,
            buffers: s,
        };
        run.read_variables();
        run
    }

    /// What a request sends for variable `v`: the client's value, or the router's own for a
    /// condition it works out. `None` when the client didn't send it.
    fn var_value(&self, v: u16) -> Option<&'p [u8]> {
        if self.program.vars[v as usize].none_of.is_some() {
            return Some(if self.buffers.values[v as usize] {
                b"true"
            } else {
                b"false"
            });
        }
        let (a, b) = self.buffers.var_spans[v as usize]?;
        Some(&self.variables[a as usize..b as usize])
    }

    fn read_variables(&mut self) {
        if !self.variables.is_empty() {
            let vars = &self.program.vars;
            let spans = &mut self.buffers.var_spans;
            parse::object_entries(self.variables, |key, start, end| {
                if let Some(i) = vars.iter().position(|v| v.name.as_bytes() == key) {
                    spans[i] = Some((start, end));
                }
            });
        }
        let variables = self.variables;
        let s = &mut self.buffers;
        s.values.extend(
            self.program
                .vars
                .iter()
                .zip(&s.var_spans)
                .map(|(v, span)| match span {
                    Some((a, b)) => &variables[*a as usize..*b as usize] == b"true",
                    None => v.default_bool.unwrap_or(false),
                }),
        );
        if !self.program.blocks.is_empty() {
            defer_null_is_true(&self.program.blocks, &s.var_spans, variables, &mut s.values);
        }
        // the router's own, from the client's
        for (i, v) in self.program.vars.iter().enumerate() {
            if let Some(atoms) = &v.none_of {
                let holds =
                    |&(a, want): &(u16, bool)| s.values.get(a as usize).is_some_and(|&x| x == want);
                s.values[i] = !atoms.iter().all(holds);
            }
        }
        if !self.program.blocks.is_empty() {
            return self.resolve_defer_blocks();
        }
        for (i, atoms) in self.program.conds.iter().enumerate() {
            s.cond_ok[i] = atoms.iter().all(|&(v, want)| s.values[v as usize] == want);
        }
    }

    /// Conditions with `@defer` blocks: a block's atom holds where its fields go out in the
    /// primary part
    #[cold]
    fn resolve_defer_blocks(&mut self) {
        let s = &mut self.buffers;
        let variables = self.variables;
        for (i, b) in self.program.blocks.iter().enumerate() {
            let deferred = b.deferred(|v| match s.var_spans[v as usize] {
                Some((a, z)) => match &variables[a as usize..z as usize] {
                    b"true" => Some(true),
                    b"false" => Some(false),
                    _ => None,
                },
                None => self.program.vars[v as usize].default_bool,
            });
            let effective_block = if deferred {
                i as u32
            } else if b.parent == NONE {
                NONE
            } else {
                s.effective_blocks[b.parent as usize]
            };
            s.effective_blocks.push(effective_block);
        }
        s.cond_vars.resize(self.program.conds.len(), true);
        for (i, atoms) in self.program.conds.iter().enumerate() {
            let mut vars = true;
            let mut primary = true;
            for &(v, want) in atoms.iter() {
                if v >= DEFER_ATOM {
                    primary &= s.effective_blocks[(v - DEFER_ATOM) as usize] == NONE;
                } else {
                    vars &= s.values[v as usize] == want;
                }
            }
            s.cond_vars[i] = vars;
            s.cond_ok[i] = vars && primary;
        }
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
                if self.data_is_null() {
                    tracing::debug!(
                        target: targets::GRAPHQL_EXECUTION,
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
    fn others_pending(&self, i: usize) -> bool {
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
    fn data_is_null(&self) -> bool {
        // a null with no error is a subgraph breaking its schema, not a failed field: the
        // fields after it still run
        if !self.program.mutation || self.buffers.errors.is_empty() {
            return false;
        }
        let done = |cell: u16| {
            self.program.requests.iter().enumerate().any(|(j, r)| {
                self.buffers.state[j] == RequestState::Done && r.root_cells.contains(&cell)
            })
        };
        crate::executor::projection::response::root_is_null(self, done)
    }

    fn finish_request(&mut self, i: u32) {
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

    /// The body of request `i`, `None` when there's nothing to send.
    fn prepare(&mut self, i: u32) -> Option<Vec<u8>> {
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
        let mut comma = false;
        for &v in r.vars.iter() {
            let Some(value) = self.var_value(v) else {
                continue;
            };
            if comma {
                body.push(b',');
            }
            comma = true;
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
                if comma {
                    body.push(b',');
                }
                comma = true;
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
        if !comma {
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
        let RequestKind::Entities(aliases) = &self.program.requests[request as usize].kind else {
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
        let at = if aliases[0].ctx.is_empty() {
            a
        } else {
            wave * aliases.len() + a
        };
        let targets = self.buffers.targets.get(request as usize)?.get(at)?;
        let alias_paths = &aliases.get(a)?.paths;
        // an object can sit at several places too: merged duplicates share what's under them
        let mut objects: Vec<u32> = (targets.iter().filter(|t| t.1 == index))
            .map(|t| t.0)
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
    fn find_paths(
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
        let mut frontier = std::mem::take(&mut self.buffers.frontier);
        let mut next = std::mem::take(&mut self.buffers.next);
        frontier.clear();
        frontier.push(self.root);
        for step in path.iter() {
            next.clear();
            for &cell in &frontier {
                self.step(cell, step.on, step.field, &mut next);
            }
            std::mem::swap(&mut frontier, &mut next);
            if frontier.is_empty() {
                break;
            }
        }
        if path.iter().any(|s| s.field == NO_FIELD) {
            frontier.clear();
        }
        for &cell in &frontier {
            flatten(&self.arena, cell, out);
        }
        self.buffers.frontier = frontier;
        self.buffers.next = next;
    }

    fn step(&self, cell: Cell, on: u32, field: u16, out: &mut Vec<Cell>) {
        match cell {
            Cell::Object { class, first } => {
                if field == NO_FIELD {
                    return;
                }
                if on != NO_SET {
                    let tn = self.typename(first, self.program.classes[class as usize].typename);
                    let names = &self.program.type_sets[on as usize];
                    if !tn.is_some_and(|n| names.iter().any(|t| &**t == n)) {
                        return;
                    }
                }
                let v = self.arena.cells[(first + field as u32) as usize];
                flatten(&self.arena, v, out);
            }
            Cell::List { start, len } => {
                for i in 0..len {
                    let item = self.arena.items[(start + i) as usize];
                    self.step(item, on, field, out);
                }
            }
            _ => {}
        }
    }

    /// Hands back the body of request `i`.
    /// Hands back the body of request `i`. Its errors are the caller's to add (it knows how
    /// the client wants them), see `Completion`.
    pub fn complete(&mut self, ticket: Ticket, body: Bytes) -> Completion {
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
            &body,
        )
        .and_then(|parsed| readable_errors(parsed, &body))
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

    /// The request an `PreparedRequest::request_id` ticket is for. Requests sent in parts (one per
    /// group of @fromContext values) get one ticket per part.
    pub fn request_of(&self, ticket: Ticket) -> u32 {
        self.part_of(ticket).0
    }

    fn part_of(&self, Ticket(ticket): Ticket) -> (u32, Group) {
        let n = self.program.requests.len() as u32;
        if ticket < n {
            return (ticket, Group::default());
        }
        self.buffers.parts[(ticket - n) as usize]
    }

    fn finish_part(&mut self, i: u32) {
        let left = &mut self.buffers.parts_left[i as usize];
        *left -= 1;
        if *left == 0 {
            self.finish_request(i);
        }
    }

    /// Whether request `i` has @fromContext values: sent in parts, see `prepare_parts`
    #[inline]
    fn in_parts(&self, i: usize) -> bool {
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
    fn prepare_parts(&mut self, i: u32, out: &mut Vec<PreparedRequest>) -> bool {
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
                for (a, alias) in aliases.iter().enumerate() {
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
                    write_wave_vars(&mut vars, alias, part, values, suffix, only);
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
    fn ctx_groups(&mut self, alias: &Alias, by_type: &[TypeSplit]) -> Vec<Part> {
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
    fn split_type(&self, by_type: &[TypeSplit], typename: u16, first: u32) -> u32 {
        let Some(n) = self.typename(first, typename) else {
            return 0;
        };
        by_type.iter().position(|(t, _, _)| &**t == n).unwrap_or(0) as u32
    }

    /// `collect`'s work for one entity of a request sent in parts: writes its representation
    /// into `reps` unless the same one is there. Its index there, `None` when it can't be sent.
    /// ponytail: the same as `collect`'s loop body (without entity reuse), apart so that one
    /// stays as it is
    fn part_rep(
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
    fn walk_anc(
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
    fn is_in(&self, class: u32, first: u32, on: u32) -> bool {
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
    fn ctx_value(&self, cell: Cell, steps: &[Step], out: &mut Vec<u8>) -> bool {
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

    /// Adds an error, a JSON object the caller wrote.
    pub fn error(&mut self, error: &[u8]) {
        if !self.buffers.errors.is_empty() {
            self.buffers.errors.push(b',');
        }
        self.buffers.errors.extend_from_slice(error);
        self.buffers.error_count += 1;
        self.buffers.failed = true;
    }

    fn merge(&mut self, i: u32, group: Group, data: Cell) {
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
                for &cell in &found {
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
                    for &(target, idx) in targets {
                        if idx >= len {
                            continue;
                        }
                        let item = self.arena.items[(start + idx) as usize];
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

    fn add_error(&mut self, i: u32, message: &str) {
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
        self.finish_masked(extensions, None, None)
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

    /// `finish_with`, with the fields `rejected` marks written as null
    pub(crate) fn finish_masked(
        mut self,
        extensions: &[u8],
        rejected: Option<&crate::pipeline::trie::Trie>,
        patches: Option<&crate::executor::projection::response::Patch>,
    ) -> (Vec<u8>, usize) {
        let hint = self
            .program
            .output_hint
            .load(std::sync::atomic::Ordering::Relaxed) as usize;
        // slack for the writer's word copies past the end, so the last one doesn't double it
        let mut out = Vec::with_capacity(hint + 64);
        self.ensure_root();
        let error_count = crate::executor::projection::response::response(
            &self, extensions, rejected, patches, &mut out,
        );
        self.program
            .output_hint
            .store(out.len() as u32, std::sync::atomic::Ordering::Relaxed);
        let mut arena = std::mem::take(&mut self.arena);
        arena.run = std::mem::take(&mut self.buffers);
        arena.give_back();
        (out, error_count)
    }
}

/// The objects in `cell`, lists flattened, into `out`
#[inline]
/// `@defer(if: $d)` with `"d": null` defers, like a missing `if` (its default is `true`):
/// fetch conditions read `$d` as true then, the same as the deferral does
#[cold]
fn defer_null_is_true(
    blocks: &[crate::fast_exec::program::DeferBlock],
    spans: &[Option<(u32, u32)>],
    variables: &[u8],
    values: &mut [bool],
) {
    for v in blocks.iter().filter_map(|b| b.var) {
        if let Some((a, z)) = spans[v as usize] {
            if &variables[a as usize..z as usize] == b"null" {
                values[v as usize] = true;
            }
        }
    }
}

fn flatten(arena: &Arena, cell: Cell, out: &mut Vec<Cell>) {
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
fn flatten_nested(arena: &Arena, cell: Cell, out: &mut Vec<Cell>) {
    flatten(arena, cell, out)
}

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

#[allow(dead_code)]
const _: u32 = NO_CLASS;

/// `,"name":value` of `alias`'s @fromContext variables and representations in one wave, each
/// name with `_{suffix}` when there are copies. The values come from `values`, the entities
/// from `part`; null values without a group, no entities without a part.
fn write_wave_vars(
    out: &mut Vec<u8>,
    alias: &Alias,
    part: Option<&Part>,
    values: Option<&Part>,
    suffix: Option<usize>,
    only: Option<&[u16]>,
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

// ---- the transport around a run -------------------------------------------------------------

/// A run with every subgraph answered, the response not written yet
pub(crate) struct Executed<'p, 's> {
    pub(crate) run: OperationRun<'p, 's>,
    /// The response's `extensions`, a JSON object (empty when there are none)
    pub(crate) extensions: Vec<u8>,
    pub(crate) response_headers: ResponseHeaderAggregator,
    with_headers: usize,
    /// `cache-control` is final already (plugins saw it)
    finalized: bool,
    /// What the subgraphs' responses cost, for demand control's actual cost
    subgraph_cost: u64,
}

impl Executed<'_, '_> {
    /// The actual cost: what the subgraphs' responses cost, or the response's own shape
    pub(crate) fn actual_cost(
        &self,
        demand_control: &DemandControlExecutionContext,
        variables: &Option<VariablesMap>,
        rejected: Option<&crate::pipeline::trie::Trie<'_>>,
    ) -> u64 {
        actual_cost(
            &self.run,
            self.subgraph_cost,
            demand_control,
            variables,
            rejected,
        )
    }
    /// `cache-control` from what the subgraphs said, stricter for mutations and errors
    pub(crate) fn finalize_headers(&mut self, errors: bool) {
        cache_control::finalize(
            &mut self.response_headers,
            self.run.program.mutation || errors,
            self.with_headers,
        );
        self.finalized = true;
    }

    /// Writes the response, with what plugins changed in `patches`
    pub(crate) fn finish(
        mut self,
        rejected: Option<&crate::pipeline::trie::Trie<'_>>,
        patches: Option<&crate::executor::projection::response::Patch>,
        response_header_sink: &ResponseHeaderSink,
    ) -> PlanExecutionOutput {
        let mutation = self.run.program.mutation;
        let (body, error_count) = self.run.finish_masked(&self.extensions, rejected, patches);
        // what the client got: a null went up to `data` (or a plugin nulled it)
        let data_is_null = body.starts_with(b"{\"data\":null");
        summary::record(|s| s.set_partial_response(error_count > 0 && !data_is_null));
        if !self.finalized {
            cache_control::finalize(
                &mut self.response_headers,
                mutation || error_count > 0,
                self.with_headers,
            );
        }
        response_header_sink.store(self.response_headers);
        PlanExecutionOutput {
            body,
            error_count,
            status_code: StatusCode::OK,
        }
    }
}

/// Runs the plan: sends the subgraph requests and merges what they answer
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_query_plan<'p>(
    program: &'p ExecutionProgram,
    fast: &'p PlannerSchemas<'_>,
    variables: &'p [u8],
    supergraph: &SelectedSupergraph,
    shared_state: &RouterSharedState,
    client_request: &ClientRequestDetails<'_>,
    connection_fingerprint: Option<ConnectionFingerprint>,
    // the plan for `extensions.queryPlan`, as JSON
    query_plan: Option<&[u8]>,
    // members of `extensions` every subgraph request gets (forwarded JWT claims), as JSON
    request_extensions: Option<&[u8]>,
    plugin_req_state: Option<&PluginRequestState<'_>>,
    // with the coerced variables, to price input objects
    demand_control: Option<(&DemandControlExecutionContext, &Option<VariablesMap>)>,
    // a subscription's event: the answer of its own request, which isn't sent
    mut event: Option<&SubgraphResponse<'_>>,
    // `@defer`: called as requests finish, with the one that just did. True stops the run,
    // every part is out.
    mut progress: Option<&mut Progress<'_, 'p>>,
    // merge identical in-flight subgraph requests (queries, unless a plugin said otherwise)
    dedupe: bool,
    // the root fields the router answers itself, see `OperationRun::answer_root`
    local: Option<Bytes>,
) -> Result<Executed<'p, 'p>, PipelineError> {
    let executors = &supergraph.runtime.subgraph_executor_map;
    let headers_plan = &supergraph.runtime.headers_plan;
    // a single response's or a part's errors are masked after the telemetry recorded them, and
    // after the plugins' hooks saw them. An event goes out as the run writes it
    let masking = supergraph
        .runtime
        .error_masking
        .as_ref()
        .as_ref()
        .filter(|_| plugin_req_state.is_none() && event.is_some());
    let mut run = OperationRun::new(program, fast.schema(), variables);
    if let Some(local) = local {
        run.answer_root(local);
    }
    let mut outgoing = Vec::new();
    let mut inflight = FuturesUnordered::new();
    let mut response_headers = ResponseHeaderAggregator::default();
    let extensions_plan = &*shared_state.extensions_plan;
    // bodies with `extensions`, read once everything is in
    let mut extensions: Vec<(Bytes, u32, u32)> = Vec::new();
    let mut with_headers = 0usize;
    let mut subgraph_cost = 0u64;
    let mut answered = false;
    let mut last = None;
    loop {
        run.prepare_ready_requests(&mut outgoing);
        for PreparedRequest {
            ticket: request,
            mut body,
        } in outgoing.drain(..)
        {
            if is_subscription(program, run.request_of(request)) {
                if let Some(event) = event.take() {
                    answer_with_event(&mut run, request, event, masking);
                    answered = true;
                    continue;
                }
            }
            if let Some(members) = request_extensions {
                with_extensions(&mut body, members);
            }
            let sg = &*program.requests[run.request_of(request) as usize].sg_name;
            let span = subgraph_span(sg, &body);
            // a mutation's entity calls are queries: APQ retries them with the full text
            let is_query = !body.starts_with(b"{\"query\":\"mutation");
            let mut headers = HeaderMap::new();
            let affected = program.requests[run.request_of(request) as usize]
                .affected_path
                .as_deref();
            let modified =
                modify_subgraph_request_headers(headers_plan, sg, client_request, &mut headers)
                    .with_plan_context(LazyPlanContext {
                        subgraph_name: || Some(sg.to_string()),
                        affected_path: || affected.map(str::to_string),
                    });
            // a header rule that fails fails this request only, like a subgraph that's down
            if let Err(err) = modified {
                log_failure(&err);
                run.fail_with(request, &error_json(GraphQLError::from(&err), masking));
                answered = true;
                continue;
            }
            let execution_request = SubgraphExecutionRequest {
                query: "",
                document_name_write_pos: 0,
                dedupe,
                operation_name: None,
                variables: None,
                headers,
                raw_variable_values: None,
                extensions: None,
                custom_scalar_paths: None,
                connection_fingerprint,
                query_hash: None,
                is_query,
                body: Some(body),
                unparsed_body: true,
            };
            inflight.push(async move {
                let response = executors
                    .execute(
                        sg,
                        execution_request,
                        client_request,
                        plugin_req_state,
                        demand_control.map(|(dc, _)| dc),
                    )
                    .instrument(span.span.clone())
                    .await;
                (request, sg, response, span)
            });
        }
        if let Some(progress) = progress.as_deref_mut() {
            if progress(
                &mut run,
                last.take(),
                &extensions,
                &mut response_headers,
                subgraph_cost,
            ) {
                break;
            }
        }
        if run.is_done() {
            break;
        }
        // the event answered its request here, what depends on it is ready now
        if std::mem::take(&mut answered) {
            continue;
        }
        let Some((request, sg, response, span)) = inflight.next().await else {
            break;
        };
        // `request` is a ticket: a request sent in parts has one per part
        let index = run.request_of(request) as usize;
        last = Some(index as u32);
        let affected = program.requests[index].affected_path.as_deref();
        let context = || LazyPlanContext {
            subgraph_name: || Some(sg.to_string()),
            affected_path: || affected.map(str::to_string),
        };
        // the subgraph's response headers, by the header rules, failed or not
        let mut apply_headers = |headers: &http::HeaderMap, run: &mut OperationRun| {
            let applied = apply_subgraph_response_headers(
                headers_plan,
                sg,
                headers,
                client_request,
                &mut response_headers,
            )
            .with_plan_context(context());
            if let Err(err) = applied {
                log_failure(&err);
                run.error(&error_json(GraphQLError::from(&err), masking));
            }
        };
        let response = match response.with_plan_context(context()) {
            Ok(response) => response,
            Err(err) => {
                if let Some(headers) = err.subgraph_response_headers() {
                    apply_headers(headers, &mut run);
                }
                log_failure(&err);
                let error = GraphQLError::from(&err);
                span.record_error_count(1);
                span.record_errors(|| vec![(&error).into()]);
                run.fail_with(request, &error_json(error, masking));
                continue;
            }
        };
        if let Some(headers) = &response.headers {
            apply_headers(headers, &mut run);
        }
        // only a response with headers could have sent `cache-control`: a plugin's answer
        // without any doesn't take `public` away from the subgraphs that sent it
        if response.headers.is_some() {
            with_headers += 1;
        }
        let bytes = response.bytes.unwrap_or_default();
        let completion = run.complete(request, bytes.clone());
        if let (Some((dc, variables)), Completion::Done { .. }) = (demand_control, &completion) {
            subgraph_cost =
                subgraph_cost.saturating_add(response_cost(dc, index, &bytes, variables));
        }
        if let Completion::Done {
            extensions: Some((a, b)),
            ..
        } = completion
        {
            if extensions_plan.propagate.is_some() {
                extensions.push((bytes.clone(), a, b));
            }
        }
        match completion {
            Completion::Done { errors: None, .. } => {}
            Completion::Done {
                errors: Some((a, b)),
                ..
            } => {
                let entity = matches!(
                    program.requests[index].kind,
                    crate::fast_exec::program::RequestKind::Entities(_)
                );
                subgraph_errors(
                    &mut run,
                    &span,
                    &bytes[a as usize..b as usize],
                    sg,
                    index as u32,
                    affected,
                    entity.then_some(request),
                    masking,
                    progress.is_none(),
                    matches!(
                        program.requests[index].kind,
                        crate::fast_exec::program::RequestKind::Query(_)
                    ),
                );
            }
            Completion::Invalid => {
                // the usual reader names what's wrong with the body
                let err = SubgraphResponse::deserialize_from_bytes(bytes, None)
                    .err()
                    .unwrap_or(SubgraphExecutorError::MalformedResponse(None));
                let err = Err::<(), _>(err).with_plan_context(context()).unwrap_err();
                log_failure(&err);
                let error = GraphQLError::from(&err);
                span.record_error_count(1);
                span.record_errors(|| vec![(&error).into()]);
                run.error(&error_json(error, masking));
                // the usual pipeline stops at the body, the status isn't reported too
                continue;
            }
        }
        if let Some(status) = response.status.filter(|s| !s.is_success()) {
            run.request_failed(index as u32);
            let mut error = GraphQLError::create_from_status_code(&status, sg);
            if let Some(path) = affected {
                error = error.add_affected_path(path);
            }
            run.error(&error_json(error, masking));
        }
    }
    let mut extensions = merged_extensions(extensions_plan, &extensions);
    if let Some(plan) = query_plan {
        with_query_plan(&mut extensions, plan);
    }
    run.ensure_root();
    Ok(Executed {
        run,
        extensions,
        response_headers,
        with_headers,
        finalized: false,
        subgraph_cost,
    })
}

/// The actual cost: what the subgraphs' responses cost (`subgraph_cost`), or the shape of what
/// the run writes
fn actual_cost(
    run: &OperationRun<'_, '_>,
    subgraph_cost: u64,
    demand_control: &DemandControlExecutionContext,
    variables: &Option<VariablesMap>,
    rejected: Option<&crate::pipeline::trie::Trie<'_>>,
) -> u64 {
    let CompiledActualCostPlan::ByResponseShape(plan) = demand_control.actual.cost_plan.as_ref()
    else {
        return subgraph_cost;
    };
    let mut body = b"{\"data\":".to_vec();
    crate::executor::projection::response::typed_data(run, rejected, &mut body);
    body.push(b'}');
    let Ok(response) = SubgraphResponse::deserialize_from_bytes(body.into(), None) else {
        return 0;
    };
    estimate_actual_response_shape_cost_with_compiled_plan(
        plan,
        &response.data,
        variables,
        &demand_control.actual.supergraph.schemas().supergraph_state,
    )
}

/// A `progress` callback for one run's lifetime. Written as a closure's own parameter type,
/// `Run<'_, '_>` would take any lifetime, and the plugins it hands the run to need this one.
fn one_run<'p, F>(f: F) -> F
where
    F: FnMut(
        &mut OperationRun<'p, 'p>,
        Option<u32>,
        &[(Bytes, u32, u32)],
        &mut ResponseHeaderAggregator,
        u64,
    ) -> bool,
{
    f
}

/// The primary part's plugin hook, for one run's lifetime: see `one_run`
#[allow(clippy::type_complexity)]
fn one_run_hook<'p, F>(f: F) -> F
where
    F: FnMut(
        &mut OperationRun<'p, 'p>,
        Vec<GraphQLError>,
        Vec<u8>,
        bool,
    ) -> Option<(
        Vec<GraphQLError>,
        Vec<u8>,
        Option<crate::executor::projection::response::Patch>,
    )>,
{
    f
}

/// See `run_query_plan`'s `progress`
/// (the run, the request that just finished, the bodies with `extensions` so far, the
/// response headers so far, what the subgraphs' responses cost so far)
pub(crate) type Progress<'a, 'p> = dyn FnMut(
        &mut OperationRun<'p, 'p>,
        Option<u32>,
        &[(Bytes, u32, u32)],
        &mut ResponseHeaderAggregator,
        u64,
    ) -> bool
    + Send
    + 'a;

/// What an incremental (`@defer`) response runs with, owned by its stream
pub(crate) struct DeferRun {
    pub(crate) program: Arc<ExecutionProgram>,
    pub(crate) supergraph: SelectedSupergraph,
    pub(crate) shared_state: Arc<RouterSharedState>,
    /// The coerced variables, as JSON
    pub(crate) variables: Vec<u8>,
    pub(crate) connection_fingerprint: Option<ConnectionFingerprint>,
    pub(crate) request_extensions: Option<Vec<u8>>,
    pub(crate) query_plan: Option<Vec<u8>>,
    pub(crate) format: IncrementalFormat,
    /// When the request times out: the parts still pending then fail
    pub(crate) deadline: Option<std::time::Instant>,
    /// Errors from before the run (authorization's), masked
    pub(crate) errors: Vec<GraphQLError>,
    /// The fields those errors are for, written as null whatever the run has
    pub(crate) rejected: Vec<Vec<crate::pipeline::execution::RejectedPathSegment>>,
    pub(crate) response_header_sink: ResponseHeaderSink,
    pub(crate) plugins: Option<crate::pipeline::execution::DeferredHookContext>,
    /// `graphql.operation`, kept open until the last part like `graphql.execute`
    pub(crate) operation_span: GraphQLOperationSpan,
    pub(crate) demand_control: Option<Arc<DemandControlExecutionContext>>,
    pub(crate) variable_payload: Arc<CoerceVariablesPayload>,
    /// The root fields the router answers itself, see `OperationRun::answer_root`
    pub(crate) local: Option<Bytes>,
}

/// Runs the plan, each part going out once the requests it waits for are done. The primary part
/// is the head, the rest come from the stream.
pub(crate) async fn defer_query_plan(
    d: DeferRun,
    client_request: &ClientRequestDetails<'_>,
) -> Result<PlanPartsOutput, PipelineError> {
    // the client request's parts, owned by the stream
    let method = client_request.method.clone();
    let url = client_request.url.clone();
    let client_headers = client_request.headers.clone();
    let name = client_request.operation.name.map(str::to_string);
    let query = client_request.operation.query.to_string();
    let kind = client_request.operation.kind;
    let jwt = client_request.jwt.clone();
    let path_params = client_request.path_params.into_owned();
    let error_count = Arc::new(AtomicUsize::new(0));
    let counted = error_count.clone();
    let d_operation_span = d.operation_span.span.clone();
    let (tx, rx) = futures::channel::mpsc::unbounded::<Result<PartsHead, PipelineError>>();
    let part = |body| PartsHead {
        body,
        status: StatusCode::OK,
        plugin_response: false,
    };
    let answered = |output: PlanExecutionOutput| PartsHead {
        body: output.body,
        status: output.status_code,
        plugin_response: true,
    };
    let run = async move {
        let client_request = ClientRequestDetails {
            method: &method,
            url: &url,
            headers: client_headers,
            operation: OperationDetails {
                name: name.as_deref(),
                query: &query,
                kind,
            },
            jwt,
            path_params,
        };
        let fast = &d.supergraph.snapshot.schemas().fast_planner;
        let masking = d.supergraph.runtime.error_masking.as_ref().as_ref();
        let sink = &d.response_header_sink;
        // the fields to write as null, borrowed by the plugins' views too
        let segments = crate::pipeline::execution::borrow_rejected_paths(&d.rejected);
        let trie =
            (!segments.is_empty()).then(|| crate::pipeline::trie::Trie::from_paths(&segments));
        // plugins get a copy of the request, `on_execute` starts before the run
        let plugin_state = d.plugins.as_ref().map(|p| p.state.borrow());
        let mut errors = d.errors;
        let mut started = None;
        let mut dedupe = !d.program.mutation;
        if let (Some(p), Some(state)) = (d.plugins.as_ref(), plugin_state.as_ref()) {
            let start = crate::pipeline::execution::start_payload(
                state,
                &p.operation,
                &p.variables,
                &d.supergraph,
                p.estimate,
                std::mem::take(&mut errors),
            );
            match crate::pipeline::execution::run_start_hooks(state, start).await {
                Ok((start, callbacks)) => {
                    errors = start.errors;
                    dedupe = start.dedupe_subgraph_requests;
                    started = Some((callbacks, start.extensions));
                }
                Err(response) => {
                    let output = crate::pipeline::execution::on_execute_output(*response, sink);
                    counted.store(output.error_count, std::sync::atomic::Ordering::Relaxed);
                    let _ = tx.unbounded_send(Ok(answered(output)));
                    return;
                }
            }
        }
        let mut status = StatusCode::OK;
        let mut early = None;
        // errors go on the operation's span and in the metrics part by part, as they go out
        let recorder = d
            .shared_state
            .telemetry_context
            .metrics
            .graphql
            .error_recorder(Some(d.supergraph.snapshot.name.clone()));
        // the errors recorded so far
        let recorded = AtomicUsize::new(0);
        let record = |errors: &[GraphQLError]| {
            let mut total = recorded.load(std::sync::atomic::Ordering::Relaxed);
            record_found_errors(&d.operation_span, recorder.as_ref(), errors, &mut total);
            recorded.store(total, std::sync::atomic::Ordering::Relaxed);
        };
        let rejected = trie.as_ref();
        let mut incremental = Incremental::new(d.format, d.program.blocks.len(), errors);
        incremental.rejected = rejected;
        incremental.masking = masking;
        incremental.record = Some(&record);
        let extensions_plan = &*d.shared_state.extensions_plan;
        let query_plan = d.query_plan.as_deref();
        let merge = |bodies: &[(Bytes, u32, u32)], primary: bool| {
            let mut merged = merged_extensions(extensions_plan, bodies);
            if let Some(plan) = query_plan.filter(|_| primary) {
                with_query_plan(&mut merged, plan);
            }
            merged
        };
        incremental.merge = Some(&merge);
        let mut payloads = Vec::new();
        let mut progress = one_run(|run, last, bodies, headers, cost| {
            incremental.take_errors(run, last);
            incremental.take_extensions(run, last, bodies);
            let sent = incremental.primary_sent;
            let done = match plugin_state.as_ref() {
                Some(state) => {
                    // end hooks once, before the primary part. `on_graphql_error` runs for
                    // every part, only the primary part's status counts, the head goes with it
                    let mut primary = one_run_hook(|run, errors, members, has_next| {
                        let (callbacks, extensions) = started.take().unwrap_or_default();
                        // the cost of the primary part, as in `x-cost-actual`
                        let dc_cost = d.demand_control.as_deref().map(|dc| {
                            let vars = &d.variable_payload.variables_map;
                            crate::plugins::hooks::on_execute::DemandControlCost {
                                estimated: dc.evaluation.estimated_cost,
                                max: dc.operation.operation_max_cost,
                                actual: actual_cost(run, cost, dc, vars, rejected),
                            }
                        });
                        let ended = crate::pipeline::execution::run_deferred_end_hooks(
                            state, callbacks, extensions, None, run, rejected, errors, &members,
                            has_next, headers, sink, dc_cost,
                        );
                        match ended {
                            Ok(ended) => {
                                status = ended.status;
                                Some((ended.errors, ended.extension_members_json, ended.patches))
                            }
                            Err(output) => {
                                early = Some(output);
                                None
                            }
                        }
                    });
                    let mut later =
                        |errors| crate::pipeline::execution::plugin_errors(state, None, errors).0;
                    let hooks = Hooks {
                        primary: &mut primary,
                        errors: &mut later,
                    };
                    incremental.step(run, Some(hooks), &mut payloads)
                }
                None => incremental.step(run, None, &mut payloads),
            };
            if let Some(output) = early.take() {
                counted.store(output.error_count, std::sync::atomic::Ordering::Relaxed);
                let _ = tx.unbounded_send(Ok(answered(output)));
                return true;
            }
            // the response's head goes out with the primary part, never to be cached: the
            // parts after it aren't in it
            if !sent && incremental.primary_sent {
                let mut headers = std::mem::take(headers);
                // the cost so far, the rest comes after the head is out
                if let Some(dc) = d.demand_control.as_deref() {
                    let vars = &d.variable_payload.variables_map;
                    dc.apply_expose_headers(
                        &mut headers,
                        actual_cost(run, cost, dc, vars, rejected),
                    );
                }
                cache_control::forbid(&mut headers);
                sink.store(headers);
            }
            counted.store(
                incremental.error_count,
                std::sync::atomic::Ordering::Relaxed,
            );
            for body in payloads.drain(..) {
                let mut head = part(body);
                head.status = status;
                let _ = tx.unbounded_send(Ok(head));
            }
            done
        });
        let executed = run_query_plan(
            &d.program,
            fast,
            &d.variables,
            &d.supergraph,
            &d.shared_state,
            &client_request,
            d.connection_fingerprint,
            None,
            d.request_extensions.as_deref(),
            plugin_state.as_ref(),
            d.demand_control
                .as_deref()
                .map(|dc| (dc, &d.variable_payload.variables_map)),
            None,
            Some(&mut progress),
            dedupe,
            d.local.clone(),
        );
        let executed = match d.deadline {
            Some(deadline) => {
                let timer = futures_timer::Delay::new(
                    deadline.saturating_duration_since(std::time::Instant::now()),
                );
                let executed = Box::pin(executed);
                let raced = futures::future::select(timer, executed).await;
                // the timer goes first, when both are done the deadline wins
                let finished = settled(raced);
                let Some(executed) = finished else {
                    let error = crate::pipeline::error::PipelineError::from(
                        crate::pipeline::error::ClientPipelineError::TimeoutError,
                    );
                    let mut error = GraphQLError::from_message_and_code(
                        error.graphql_error_message(),
                        error.graphql_error_code(),
                    );
                    if incremental.has_pending() {
                        record(std::slice::from_ref(&error));
                    }
                    if let Some(masking) = masking {
                        masking.apply(&mut error);
                    }
                    let error = sonic_rs::to_string(&error).unwrap_or_default();
                    if let Some(body) = incremental.fail_pending(&d.program, &error) {
                        counted.store(
                            incremental.error_count,
                            std::sync::atomic::Ordering::Relaxed,
                        );
                        let _ = tx.unbounded_send(Ok(part(body)));
                    }
                    return;
                };
                executed
            }
            None => executed.await,
        };
        let mut executed = match executed {
            Ok(executed) => executed,
            Err(err) => {
                let _ = tx.unbounded_send(Err(err));
                return;
            }
        };
        // the cost of every part, for the telemetry
        if let Some(dc) = d.demand_control.as_deref() {
            executed.run.buffers.effective_blocks.fill(NONE);
            let actual = executed.actual_cost(dc, &d.variable_payload.variables_map, rejected);
            dc.report_telemetry(actual, name.as_deref(), &d.operation_span);
        }
    };
    // the execute span stays open until the last part's fetches are done
    // a span ends at its last exit, so both are entered on every poll
    let operation_span = d_operation_span;
    let run = run
        .instrument(tracing::Span::current())
        .instrument(operation_span);
    let mut stream = futures::stream::select(
        rx.map(Some),
        futures::stream::once(run).map(|()| None).boxed(),
    )
    .filter_map(futures::future::ready);
    let head = match stream.next().await {
        Some(Ok(head)) => head,
        Some(Err(err)) => return Err(err),
        // the run stops before its first part only when the request timed out
        None => return Err(crate::pipeline::error::ClientPipelineError::TimeoutError.into()),
    };
    let rest = stream
        .map(|part| match part {
            Ok(part) => part.body,
            Err(err) => FailedExecutionResult {
                errors: vec![GraphQLError::from_message_and_code(
                    err.graphql_error_message(),
                    err.graphql_error_code(),
                )],
            }
            .serialize(),
        })
        .boxed();
    Ok(PlanPartsOutput {
        head,
        rest,
        error_count,
    })
}

/// The errors of a part or a subscription event on the operation's span (`total`, the count so
/// far, goes up by them) and in the error metrics: its own, and those of what it delivers or
/// completes
fn record_part_errors(
    span: &GraphQLOperationSpan,
    recorder: Option<&crate::telemetry::metrics::graphql_metrics::GraphQLErrorMetricsRecorder>,
    body: &[u8],
    total: &mut usize,
) {
    #[derive(serde::Deserialize, Default)]
    struct Item {
        #[serde(default)]
        errors: Vec<GraphQLError>,
    }
    #[derive(serde::Deserialize, Default)]
    struct Part {
        #[serde(default)]
        errors: Vec<GraphQLError>,
        #[serde(default)]
        incremental: Vec<Item>,
        #[serde(default)]
        completed: Vec<Item>,
    }
    if span.is_disabled() && recorder.is_none() {
        return;
    }
    let part: Part = sonic_rs::from_slice(body).unwrap_or_default();
    let errors: Vec<GraphQLError> = part
        .errors
        .into_iter()
        .chain(part.incremental.into_iter().flat_map(|i| i.errors))
        .chain(part.completed.into_iter().flat_map(|i| i.errors))
        .collect();
    record_found_errors(span, recorder, &errors, total);
}

/// `errors` on the operation's span (`total`, the count so far, goes up by them) and in the
/// error metrics
fn record_found_errors(
    span: &GraphQLOperationSpan,
    recorder: Option<&crate::telemetry::metrics::graphql_metrics::GraphQLErrorMetricsRecorder>,
    errors: &[GraphQLError],
    total: &mut usize,
) {
    if errors.is_empty() {
        return;
    }
    *total += errors.len();
    span.record_error_count(*total);
    span.record_errors(|| errors.iter().map(|e| e.into()).collect());
    if let Some(recorder) = recorder {
        recorder.record_errors(|| errors.iter().map(|e| e.extensions.code.as_deref()));
    }
}

/// What a race of the deadline and the run gave: the run's result, `None` when the deadline
/// came first. Takes the race by value, so the run is dropped here.
fn settled<T, R, D>(raced: futures::future::Either<(T, R), (R::Output, D)>) -> Option<R::Output>
where
    R: std::future::Future,
{
    match raced {
        futures::future::Either::Right((output, _)) => Some(output),
        futures::future::Either::Left(_) => None,
    }
}

/// Request `index` is a subscription's own: the router subscribes with it, each event is its
/// answer
/// A subgraph request that failed (sending it, its body, its headers), for the operators: it's
/// in the response too
fn log_failure(err: &crate::executor::execution::error::PlanExecutionError) {
    match err.subgraph_name() {
        Some(subgraph) => error!(
            target: targets::GRAPHQL_EXECUTION,
            subgraph = ?subgraph,
            error = ?err,
            "Error executing step",
        ),
        None => error!(target: targets::GRAPHQL_EXECUTION, error = ?err, "Error executing step"),
    }
}

fn is_subscription(program: &ExecutionProgram, index: u32) -> bool {
    program.requests[index as usize]
        .body_prefix
        .starts_with(b"{\"query\":\"subscription")
}

/// `{"query":…,"variables":{…}}` gets `,"extensions":{…}` before its last brace
fn with_extensions(body: &mut Vec<u8>, members: &[u8]) {
    body.pop();
    body.extend_from_slice(b",\"extensions\":{");
    body.extend_from_slice(members);
    body.extend_from_slice(b"}}");
}

/// A subscription event as the answer of request `ticket`. Its errors go to the client as the
/// subgraph sent them.
fn answer_with_event(
    run: &mut OperationRun,
    ticket: Ticket,
    event: &SubgraphResponse<'_>,
    masking: Option<&ErrorMaskingRuntime>,
) {
    let mut body = b"{\"data\":".to_vec();
    let _ = sonic_rs::to_writer(&mut body, &event.data);
    body.push(b'}');
    for error in event.errors.iter().flatten() {
        run.error(&error_json(error.clone(), masking));
    }
    // no data is fine when there are errors, the request is done either way
    let _ = run.complete(ticket, Bytes::from(body));
}

/// What a subscription needs to run the plan for each event, owned by the event stream
pub(crate) struct SubscriptionRun<F> {
    pub(crate) program: Arc<ExecutionProgram>,
    pub(crate) supergraph: SelectedSupergraph,
    pub(crate) shared_state: Arc<RouterSharedState>,
    /// The coerced variables, as JSON
    pub(crate) variables: Vec<u8>,
    pub(crate) connection_fingerprint: Option<ConnectionFingerprint>,
    pub(crate) request_extensions: Option<Vec<u8>>,
    /// The subscription's request body, from [`subscription_request`]
    pub(crate) request: Vec<u8>,
    /// Writes the response of one event
    pub(crate) finish: F,
    /// What authorization and the plugins' filters left out, masked: every event has them
    pub(crate) errors: Vec<GraphQLError>,
    /// The events' errors go on it
    pub(crate) operation_span: GraphQLOperationSpan,
    /// Each event's fetches follow the subgraph budgets, and its actual cost is reported
    pub(crate) demand_control: Option<Arc<DemandControlExecutionContext>>,
    pub(crate) variable_payload: Arc<CoerceVariablesPayload>,
}

/// The subscription's request body, as a run sends it. `None` when it doesn't run, like when
/// its root field is skipped: then there's nothing to subscribe to.
pub(crate) fn subscription_request(
    program: &ExecutionProgram,
    schema: &crate::query_planner::planner::schema::Schema,
    variables: &[u8],
) -> Option<Vec<u8>> {
    let mut run = OperationRun::new(program, schema, variables);
    let mut outgoing = Vec::new();
    run.prepare_ready_requests(&mut outgoing);
    let index = outgoing
        .iter()
        .position(|o| is_subscription(program, run.request_of(o.ticket)))?;
    Some(outgoing.swap_remove(index).body)
}

/// Where the custom scalars are in the events of subscription request `body`
fn subscription_scalar_paths(
    supergraph: &SelectedSupergraph,
    body: &[u8],
) -> Option<crate::query_planner::planner::plan_nodes::CustomScalarPaths> {
    let schemas = supergraph.snapshot.schemas();
    let root = schemas.metadata.subscription_type_name?;
    let text: String = sonic_rs::get(body, &["query"]).ok()?.as_str()?.to_string();
    let doc = crate::query_planner::planner::doc::parse(&text).ok()?;
    crate::query_planner::planner::plan_nodes::custom_scalar_paths_for_document(
        &doc,
        Some(root),
        &schemas.supergraph_state,
    )
}

/// Subscribes with the subscription's own request, then runs the rest of the plan for each
/// event. The stream ends after the first error the subgraph or a run gives: the subgraph may
/// recover, but nothing says it will.
pub(crate) async fn subscribe_query_plan<F>(
    sub: SubscriptionRun<F>,
    client_request: &ClientRequestDetails<'_>,
) -> Result<PlanSubscriptionOutput, PipelineError>
where
    F: Fn(Executed<'_, '_>) -> Vec<u8> + Send + 'static,
{
    let runtime = &sub.supergraph.runtime;
    let mut body = sub.request.clone();
    if let Some(members) = &sub.request_extensions {
        with_extensions(&mut body, members);
    }
    let sg: Box<str> = sub
        .program
        .requests
        .iter()
        .find(|r| r.body_prefix.starts_with(b"{\"query\":\"subscription"))
        .map(|r| r.sg_name.clone())
        .unwrap_or_default();
    let context = || LazyPlanContext {
        subgraph_name: || Some(sg.to_string()),
        affected_path: || None,
    };
    let mut headers = HeaderMap::new();
    modify_subgraph_request_headers(&runtime.headers_plan, &sg, client_request, &mut headers)
        .with_plan_context(context())?;
    // the events' custom scalars keep their JSON as the subgraph wrote it, like a query's
    let custom_scalar_paths = subscription_scalar_paths(&sub.supergraph, &sub.request);
    let request = SubgraphExecutionRequest {
        query: "",
        document_name_write_pos: 0,
        dedupe: false,
        operation_name: None,
        variables: None,
        headers,
        raw_variable_values: None,
        extensions: None,
        custom_scalar_paths: custom_scalar_paths.as_ref(),
        connection_fingerprint: sub.connection_fingerprint,
        query_hash: None,
        is_query: false,
        body: Some(body),
        unparsed_body: true,
    };
    let mut events = runtime
        .subgraph_executor_map
        .subscribe(&sg, request, client_request)
        .await
        .with_plan_context(context())?;

    // the client request's parts, owned by the stream
    let stream_sg = sg.clone();
    let method = client_request.method.clone();
    let url = client_request.url.clone();
    let client_headers = client_request.headers.clone();
    let name = client_request.operation.name.map(str::to_string);
    let query = client_request.operation.query.to_string();
    let kind = client_request.operation.kind;
    let jwt = client_request.jwt.clone();
    let path_params = client_request.path_params.into_owned();

    let body = Box::pin(async_stream::stream! {
        let masking = sub.supergraph.runtime.error_masking.as_ref().as_ref();
        let failure = |error: GraphQLError| {
            let mut error = error;
            if let Some(masking) = masking {
                masking.apply(&mut error);
            }
            FailedExecutionResult { errors: vec![error] }.serialize()
        };
        let fast = &sub.supergraph.snapshot.schemas().fast_planner;
        let recorder = sub
            .shared_state
            .telemetry_context
            .metrics
            .graphql
            .error_recorder(Some(sub.supergraph.snapshot.name.clone()));
        let mut recorded = 0;
        while let Some(event) = events.next().await {
            let event = match event.with_plan_context(LazyPlanContext {
                subgraph_name: || Some(stream_sg.to_string()),
                affected_path: || None,
            }) {
                Ok(event) => event,
                Err(ref err) => {
                    error!(target: targets::SUBSCRIPTIONS, error = %err, "subscription failed");
                    yield failure(err.into());
                    return;
                }
            };
            // nothing to resolve: the event's errors, as the subgraph sent them
            if matches!(event.data, Value::Null) {
                let mut body = b"{\"data\":null".to_vec();
                let errors: Vec<GraphQLError> = event.errors.unwrap_or_default();
                if !errors.is_empty() || !sub.errors.is_empty() {
                    body.extend_from_slice(b",\"errors\":[");
                    // the request's own errors first, already masked
                    for (i, error) in sub.errors.iter().enumerate() {
                        if i > 0 {
                            body.push(b',');
                        }
                        let _ = sonic_rs::to_writer(&mut body, error);
                    }
                    for (i, error) in errors.into_iter().enumerate() {
                        if i > 0 || !sub.errors.is_empty() {
                            body.push(b',');
                        }
                        body.extend_from_slice(&error_json(error, masking));
                    }
                    body.push(b']');
                }
                body.push(b'}');
                record_part_errors(&sub.operation_span, recorder.as_ref(), &body, &mut recorded);
                yield body;
                continue;
            }
            let client_request = ClientRequestDetails {
                method: &method,
                url: &url,
                headers: client_headers.clone(),
                operation: OperationDetails {
                    name: name.as_deref(),
                    query: &query,
                    kind,
                },
                jwt: jwt.clone(),
                path_params: path_params.clone(),
            };
            let executed = run_query_plan(
                &sub.program,
                fast,
                &sub.variables,
                &sub.supergraph,
                &sub.shared_state,
                &client_request,
                sub.connection_fingerprint,
                None,
                sub.request_extensions.as_deref(),
                None,
                sub.demand_control
                    .as_deref()
                    .map(|dc| (dc, &sub.variable_payload.variables_map)),
                Some(&event),
                None,
                false,
                None,
            )
            .await;
            match executed {
                Ok(mut executed) => {
                    // ponytail: the cost counts fields the filters took out, the trie is
                    // built in `finish`; share it if filtered subscriptions need exact costs
                    if let Some(dc) = sub.demand_control.as_deref() {
                        executed.run.buffers.effective_blocks.fill(NONE);
                        let vars = &sub.variable_payload.variables_map;
                        let actual = executed.actual_cost(dc, vars, None);
                        dc.report_telemetry(actual, name.as_deref(), &sub.operation_span);
                    }
                    let had_errors = executed.run.buffers.error_count > 0;
                    let body = (sub.finish)(executed);
                    if had_errors || !sub.errors.is_empty() {
                        record_part_errors(&sub.operation_span, recorder.as_ref(), &body, &mut recorded);
                    }
                    yield body;
                }
                Err(err) => {
                    error!(target: targets::SUBSCRIPTIONS, error = %err, "subscription event failed");
                    yield failure(GraphQLError::from_message_and_code(
                        err.graphql_error_message(),
                        err.graphql_error_code(),
                    ));
                    return;
                }
            }
        }
    });
    Ok(PlanSubscriptionOutput {
        body,
        // errors before the stream are the request's, see the `?`s above
        error_count: 0,
    })
}

/// What request `index`'s response costs, when the actual cost is counted per subgraph
fn response_cost(
    demand_control: &DemandControlExecutionContext,
    index: usize,
    bytes: &Bytes,
    variables: &Option<VariablesMap>,
) -> u64 {
    let CompiledActualCostPlan::BySubgraph(plans) = demand_control.actual.cost_plan.as_ref() else {
        return 0;
    };
    let Some(plan) = plans.get(&(index as u64)) else {
        return 0;
    };
    let Ok(response) = SubgraphResponse::deserialize_from_bytes(bytes.clone(), None) else {
        return 0;
    };
    estimate_actual_subgraph_response_cost_with_compiled_plan(
        plan,
        &response.data,
        variables,
        &demand_control.actual.supergraph.schemas().supergraph_state,
    )
}

/// The span of one subgraph request. Its document and identity are read from the body, only
/// when the span is on.
fn subgraph_span(sg: &str, body: &[u8]) -> GraphQLSubgraphOperationSpan {
    let span = GraphQLSubgraphOperationSpan::without_document(sg);
    if span.is_disabled() {
        return span;
    }
    let (end, text) = body_query(body).unwrap_or_default();
    // a forwarded name comes right after the text
    let name = body
        .get(end..)
        .and_then(|rest| rest.strip_prefix(b",\"operationName\":"))
        .and_then(leading_string);
    // an anonymous query reads the same without `query`, as clients most often write it
    let text = match text.strip_prefix("query") {
        Some(rest) if rest.starts_with('{') => rest,
        _ => &text,
    };
    span.record_document(text);
    let operation_type = ["mutation", "subscription"]
        .into_iter()
        .find(|k| text.starts_with(k))
        .unwrap_or("query");
    span.record_operation_identity(GraphQLSpanOperationIdentity {
        name: name.as_deref(),
        operation_type,
        client_document_hash: &hash_minified_query(text).to_string(),
    });
    span
}

/// The JSON string `bytes` starts with
fn leading_string(bytes: &[u8]) -> Option<String> {
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut i = 1;
    while i < bytes.len() && bytes[i] != b'"' {
        i += if bytes[i] == b'\\' { 2 } else { 1 };
    }
    sonic_rs::from_slice(bytes.get(..=i)?).ok()
}

/// The error as the client gets it: masked as configured
fn error_json(mut error: GraphQLError, masking: Option<&ErrorMaskingRuntime>) -> Vec<u8> {
    if let Some(masking) = masking {
        masking.apply(&mut error);
    }
    sonic_rs::to_vec(&error).unwrap_or_default()
}

/// The parser only skips `errors`: they're read here, `None` (an invalid body) when they
/// aren't a list of errors, as the usual reader fails them. `"errors":null` is no errors.
fn readable_errors(mut parsed: ParsedSubgraphBody, body: &[u8]) -> Option<ParsedSubgraphBody> {
    let Some((a, b)) = parsed.errors_range else {
        return Some(parsed);
    };
    let errors =
        sonic_rs::from_slice::<Option<Vec<GraphQLError>>>(&body[a as usize..b as usize]).ok()?;
    if errors.is_none() {
        parsed.errors_range = None;
    }
    Some(parsed)
}

/// A subgraph's `errors`, as the usual pipeline reports them: its service and the path the
/// request merged at added.
#[allow(clippy::too_many_arguments)]
fn subgraph_errors(
    run: &mut crate::fast_exec::OperationRun,
    span: &GraphQLSubgraphOperationSpan,
    errors: &[u8],
    sg: &str,
    // the request they came with
    index: u32,
    affected: Option<&str>,
    entity: Option<Ticket>,
    masking: Option<&ErrorMaskingRuntime>,
    // a path from the root (root or entity request) in a response without `@defer`: cut back
    // to what the operation selects. The `@defer` writer cuts per part.
    cut: bool,
    // a query merged in at `affected`: its paths are from the subgraph's root
    merged: bool,
) {
    let Ok(errors) = sonic_rs::from_slice::<Vec<GraphQLError>>(errors) else {
        return;
    };
    if !errors.is_empty() {
        span.record_error_count(errors.len());
        span.record_errors(|| errors.iter().map(|e| e.into()).collect());
    }
    for error in errors {
        // `_entities.<i>.…` points at the places entity `i` went, an error for each. One that
        // doesn't point at an entity has no place in the client's response: no path.
        let mapped = entity.and_then(|request| {
            let path = error.path.as_ref()?;
            let paths = target_paths(run, request, path)?;
            (!paths.is_empty()).then_some(paths)
        });
        // in a request with several aliases: the path of the alias the error is at
        let batch = entity.and_then(|request| alias_affected(run, request, error.path.as_ref()));
        let affected = batch.unwrap_or(affected);
        let Some(paths) = mapped else {
            let mut error = error;
            if entity.is_some() {
                error.path = None;
            }
            // a merged query's path goes under where it was merged. Under a list there's no
            // one place: it's dropped, and the nulls the request left are its. A type
            // condition on the way drops it too.
            if merged {
                let at = affected.filter(|at| !at.contains(['@', '|']));
                match (at, error.path.as_mut()) {
                    (Some(at), Some(path)) => {
                        let mut segments: Vec<GraphQLErrorPathSegment> = at
                            .split('.')
                            .map(|k| GraphQLErrorPathSegment::String(k.to_string()))
                            .collect();
                        segments.append(&mut path.segments);
                        path.segments = segments;
                    }
                    _ => error.path = None,
                }
            }
            // a root request's path is from the root
            let from_root = entity.is_none();
            // nowhere to put it: the nulls this request left are its
            if !from_root || error.path.is_none() {
                run.request_failed(index);
            }
            push_subgraph_error(run, error, sg, affected, masking, cut && from_root);
            continue;
        };
        for path in paths {
            let mut error = error.clone();
            error.path = Some(path);
            push_subgraph_error(run, error, sg, affected, masking, cut);
        }
    }
}

fn push_subgraph_error(
    run: &mut crate::fast_exec::OperationRun,
    mut error: GraphQLError,
    sg: &str,
    affected: Option<&str>,
    masking: Option<&ErrorMaskingRuntime>,
    cut: bool,
) {
    if cut {
        crate::executor::projection::defer::cut_to_selection(run, &mut error);
    }
    error = error.add_subgraph_name(sg);
    if let Some(path) = affected {
        error = error.add_affected_path(path);
    }
    run.error(&error_json(error, masking));
}

/// `extensions` (a JSON object, empty for none) with `queryPlan` first
fn with_query_plan(extensions: &mut Vec<u8>, plan: &[u8]) {
    let rest = match extensions.split_first() {
        Some((b'{', rest)) if rest != b"}" => rest.to_vec(),
        _ => Vec::new(),
    };
    extensions.clear();
    extensions.extend_from_slice(b"{\"queryPlan\":");
    extensions.extend_from_slice(plan);
    if rest.is_empty() {
        extensions.push(b'}');
    } else {
        extensions.push(b',');
        extensions.extend_from_slice(&rest);
    }
}

/// The subgraphs' `extensions`, merged as configured, as a JSON object (empty for none)
fn merged_extensions(plan: &ExtensionsPlan, bodies: &[(Bytes, u32, u32)]) -> Vec<u8> {
    if bodies.is_empty() {
        return Vec::new();
    }
    let values: Vec<Value> = bodies
        .iter()
        .filter_map(|(body, a, b)| sonic_rs::from_slice(&body[*a as usize..*b as usize]).ok())
        .collect();
    let mut aggregator = ExtensionsAggregator::default();
    for value in &values {
        apply_subgraph_extensions(plan, value, &mut aggregator);
    }
    let mut merged = std::collections::HashMap::new();
    aggregator.merge_into(&mut merged);
    if merged.is_empty() {
        return Vec::new();
    }
    sonic_rs::to_vec(&merged).unwrap_or_default()
}

/// An entity error's path, `["_entities", i, …]`, as the places in the response entity `i` went
/// `affectedPath` of an error of entity request ticket `request` with several aliases: the
/// path of the alias the error's path starts at, when it has one. `None` with one alias: the
/// request's own is it.
fn alias_affected<'p>(
    run: &crate::fast_exec::OperationRun<'p, '_>,
    request: Ticket,
    path: Option<&GraphQLErrorPath>,
) -> Option<Option<&'p str>> {
    let program = run.program;
    let r = &program.requests[run.request_of(request) as usize];
    let crate::fast_exec::program::RequestKind::Entities(aliases) = &r.kind else {
        return None;
    };
    if aliases.len() < 2 {
        return None;
    }
    let a = match path.and_then(|p| p.segments.first()) {
        Some(GraphQLErrorPathSegment::String(name)) => batch_alias(name),
        _ => None,
    };
    Some(a.and_then(|a| aliases.get(a)?.affected.as_deref()))
}

/// Alias `a` of `_e{a}`, or of its copy `_e{a}_{k}`
fn batch_alias(name: &str) -> Option<usize> {
    let n = name.strip_prefix("_e")?;
    n.split('_').next()?.parse().ok()
}

fn target_paths(
    run: &crate::fast_exec::OperationRun,
    request: Ticket,
    path: &GraphQLErrorPath,
) -> Option<Vec<GraphQLErrorPath>> {
    let [GraphQLErrorPathSegment::String(alias), GraphQLErrorPathSegment::Index(i), rest @ ..] =
        path.segments.as_slice()
    else {
        return None;
    };
    let targets = run.entity_target_paths(request, alias, *i as u32)?;
    let paths = targets
        .into_iter()
        .map(|target| {
            let mut segments: Vec<GraphQLErrorPathSegment> = target
                .into_iter()
                .map(|s| match s {
                    crate::fast_exec::PathSeg::Key(k) => {
                        GraphQLErrorPathSegment::String(k.to_string())
                    }
                    crate::fast_exec::PathSeg::Index(i) => GraphQLErrorPathSegment::Index(i),
                })
                .collect();
            segments.extend_from_slice(rest);
            GraphQLErrorPath { segments }
        })
        .collect();
    Some(paths)
}
