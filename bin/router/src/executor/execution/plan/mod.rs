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

use crate::executor::execution::client_request_details::ClientRequestDetails;
use crate::executor::execution::demand_control::{
    estimate_actual_response_shape_cost_with_compiled_plan,
    estimate_actual_subgraph_response_cost_with_compiled_plan, CompiledActualCostPlan,
    DemandControlExecutionContext,
};
use crate::executor::execution::entity_reuse::SourceObject;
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
use crate::executor::projection::request::{mix_cell, rep_by_name};
use crate::executor::response::graphql_error::GraphQLError;
use crate::executor::response::graphql_error::{GraphQLErrorPath, GraphQLErrorPathSegment};
use crate::executor::response::storage::{Arena, Cell};
use crate::executor::response::subgraph_response::parse_body;
use crate::executor::response::subgraph_response::ParsedSubgraphBody;
use crate::executor::response::subgraph_response::SubgraphResponse;
use crate::executor::response::value::Value;
use crate::executor::variables::{CoercedVariables, NO_VARIABLES};
use crate::fast_exec::program::{
    Alias, Atom, CtxVar, ExecutionProgram, Part, Path, RequestKind, RunConditions, Step, TypeSplit,
    GROUP_WAVES, NO_FIELD, NO_SET,
};
use crate::pipeline::error::PipelineError;
use crate::query_planner::fast::PlannerSchemas;
use crate::query_planner::planner::cond::RunWhen;
use crate::query_planner::planner::plan_nodes::hash_minified_query;
use crate::schema_state::SelectedSupergraph;
use crate::shared_state::RouterSharedState;
use crate::telemetry::logging::{summary, targets};
use crate::telemetry::traces::spans::graphql::{
    GraphQLOperationSpan, GraphQLSpanOperationIdentity, GraphQLSubgraphOperationSpan,
};

pub(crate) mod driver;
mod incremental;
pub(crate) use incremental::{record_found_errors, RecordedErrors};
mod merge;
mod parts;
mod prepare;
mod scheduler;
mod subgraph;
mod subscription;
mod unwritten;
mod variables;
pub(crate) use self::driver::*;
pub(crate) use self::incremental::*;
pub(crate) use self::merge::*;
pub(crate) use self::subgraph::with_query_plan;
use self::subgraph::*;
pub(crate) use self::subscription::*;

pub type VariablesMap = HashMap<String, sonic_rs::Value>;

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
struct ContextGroup {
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
    targets: Vec<EntityTarget>,
}

/// An entity a request sends, and the object its answer merges into
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EntityTarget {
    /// The object's first cell
    pub(crate) object: u32,
    /// The entity's index in the request's representations
    pub(crate) entity: u32,
}

// one per entity sent, kept between requests
const _: () = assert!(std::mem::size_of::<EntityTarget>() == 8);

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
    /// Too large for the response's `u32` offsets: nothing merged, and the run has its error
    TooLarge,
}

pub struct OperationRun<'p, 's> {
    pub(crate) program: &'p ExecutionProgram,
    pub(crate) schema: &'p Schema<'s>,
    pub(crate) arena: Arena,
    variables: RunVariables<'p>,
    pub(crate) root: Cell,
    remaining_requests: usize,
    /// Everything else a run needs, kept with the pooled arena so a run allocates nothing
    pub(crate) buffers: RunBuffers,
}

/// A run's variables. A pointer either way: the run is moved around, so its size costs time.
enum RunVariables<'p> {
    Borrowed(&'p CoercedVariables),
    /// Made from JSON for a test or a bench, see `OperationRun::new`
    Owned(Box<CoercedVariables>),
}

impl std::ops::Deref for RunVariables<'_> {
    type Target = CoercedVariables;

    fn deref(&self) -> &CoercedVariables {
        match self {
            Self::Borrowed(variables) => variables,
            Self::Owned(variables) => variables,
        }
    }
}

/// How often the requests of a run sent a variable
enum VarSent {
    Never,
    Once,
    /// Its JSON, to copy it instead of writing it out each time
    Again(Box<[u8]>),
}

/// The per-run buffers, pooled with the arena.
#[derive(Default)]
pub struct RunBuffers {
    /// How often requests sent each variable
    var_sent: Vec<VarSent>,
    /// Per variable, whether it holds (the client's boolean, its default, or the router's own
    /// condition)
    var_flags: Vec<bool>,
    pub(crate) cond_ok: Vec<bool>,
    /// `@defer` only: per condition, whether its variables hold (blocks left out)
    pub(crate) cond_vars: Vec<bool>,
    /// `@defer` only: per block, the part its fields go out in: its own, or for a block that
    /// isn't deferred its parent's. Read it with `effective_part`.
    pub(crate) effective_blocks: Vec<Part>,
    state: Vec<RequestState>,
    /// A mutation field made `data` null, nothing more is sent
    stopped: bool,
    /// unfinished dependencies per request
    waiting_on: Vec<u32>,
    /// entity targets of each sent request, per alias
    targets: Vec<Vec<Vec<EntityTarget>>>,
    /// Errors so far, as JSON array elements separated by commas
    pub(crate) errors: Vec<u8>,
    /// How many errors `errors` has
    pub(crate) error_count: usize,
    /// Something failed in this run, even when `@defer` already sent its errors
    pub(crate) failed: bool,
    /// The response had errors before the run (start hooks, authorization): a null a mutation
    /// field leaves may be theirs
    pub(crate) errors_before: bool,
    /// Requests that failed, or sent errors the router couldn't place: the nulls under them
    /// are theirs, they get no error of their own
    pub(crate) failed_requests: Vec<u32>,
    pub(crate) seen: FxMap<u64, u32>,
    /// Entity reuse: source objects by representation fingerprint
    pub(crate) sources: FxMap<u64, SourceObject>,
    pub(crate) reuse_found: Vec<Cell>,
    /// Requests sent in parts (one per group of @fromContext values): (request, group) of
    /// each ticket past the requests, see `request_of`
    parts: Vec<(u32, Group)>,
    /// parts not back yet, per request
    parts_left: Vec<u32>,
    pub(crate) found: Vec<Cell>,
    frontier: Vec<Cell>,
    next: Vec<Cell>,
    /// Merging an alias's entities: per entity, whether it went to a place already
    merged: Vec<bool>,
    /// Entity merges waiting for every copy: (width, target block, source block)
    staged: Vec<(u16, u32, u32)>,
}

impl RunBuffers {
    /// The part where `part`'s fields go out: a block that isn't deferred goes out with its
    /// parent.
    #[inline]
    pub(crate) fn effective_part(&self, part: Part) -> Part {
        match part {
            Part::Primary => Part::Primary,
            Part::Deferred(block) => self.effective_blocks[block as usize],
        }
    }
}

fn vec_bytes<T>(v: &Vec<T>) -> usize {
    v.capacity() * size_of::<T>()
}

/// A map's slot is its entry plus a control byte
fn map_bytes<K, V, S>(m: &HashMap<K, V, S>) -> usize {
    m.capacity() * (size_of::<(K, V)>() + 1)
}

// Keep reset and retention accounting in sync for flat collections.
macro_rules! pooled_collections {
    (vectors: [$($vector:ident),*], maps: [$($map:ident),*]) => {
        fn clear_collections(&mut self) {
            $(self.$vector.clear();)*
            $(self.$map.clear();)*
        }

        fn collection_bytes(&self) -> usize {
            0 $(+ vec_bytes(&self.$vector))* $(+ map_bytes(&self.$map))*
        }
    };
}

impl RunBuffers {
    pooled_collections! {
        vectors: [
            var_sent, var_flags, cond_ok, cond_vars, effective_blocks, state, waiting_on,
            errors, failed_requests, reuse_found, parts, parts_left, found, frontier, next,
            merged, staged
        ], maps: [seen, sources]
    }

    pub fn clear(&mut self) {
        self.clear_collections();
        self.stopped = false;
        self.error_count = 0;
        self.failed = false;
        self.errors_before = false;
        // Keep the per-alias allocations for the next run. The pool charges
        // their capacities against its byte budget even when they are empty.
        for targets in self.targets.iter_mut().flatten() {
            targets.clear();
        }
    }

    pub fn estimated_retained_bytes(&self) -> usize {
        let targets = vec_bytes(&self.targets)
            + self.targets.iter().map(vec_bytes).sum::<usize>()
            + self.targets.iter().flatten().map(vec_bytes).sum::<usize>();
        targets + self.collection_bytes()
    }
}

#[cfg(test)]
mod buffer_tests {
    use super::*;

    #[test]
    fn clearing_targets_keeps_only_their_budgeted_storage() {
        let mut buffers = RunBuffers::default();
        buffers.targets.push(vec![Vec::new()]);
        let before = buffers.estimated_retained_bytes();
        buffers.targets[0][0].push(EntityTarget {
            object: 42,
            entity: 3,
        });
        let capacity = buffers.targets[0][0].capacity();
        buffers.clear();
        assert!(buffers.targets[0][0].is_empty());
        assert_eq!(buffers.targets[0][0].capacity(), capacity);
        assert_eq!(
            buffers.estimated_retained_bytes() - before,
            capacity * size_of::<(u32, u32)>()
        );
    }
}

impl<'p, 's> OperationRun<'p, 's> {
    /// An empty run to leave in this one's place while plugins have it. Allocates nothing.
    pub(crate) fn empty_placeholder(&self) -> Self {
        OperationRun {
            program: self.program,
            schema: self.schema,
            arena: Arena::default(),
            variables: RunVariables::Borrowed(&NO_VARIABLES),
            root: Cell::Missing,
            remaining_requests: 0,
            buffers: RunBuffers::default(),
        }
    }

    /// A run with the variables in the JSON object `variables`, unchecked. For tests and benches.
    #[doc(hidden)]
    pub fn new(program: &'p ExecutionProgram, schema: &'p Schema<'s>, variables: &[u8]) -> Self {
        let names = program.vars.iter().map(|v| &*v.name);
        let variables = CoercedVariables::unchecked_for(names, variables);
        Self::with(program, schema, RunVariables::Owned(Box::new(variables)))
    }

    /// `variables`: of the operation `program` was built from
    pub fn with_variables(
        program: &'p ExecutionProgram,
        schema: &'p Schema<'s>,
        variables: &'p CoercedVariables,
    ) -> Self {
        debug_assert!(
            variables.are_first_in(program.vars.iter().map(|v| &*v.name)),
            "a variable's id in the program is its slot"
        );
        Self::with(program, schema, RunVariables::Borrowed(variables))
    }

    fn with(
        program: &'p ExecutionProgram,
        schema: &'p Schema<'s>,
        variables: RunVariables<'p>,
    ) -> Self {
        let n = program.requests.len();
        let (mut arena, mut s) = Arena::take();
        arena.guesses.resize(
            program.guesses as usize,
            crate::executor::response::storage::NO_GUESS,
        );
        s.cond_ok.resize(program.conds.len(), true);
        s.state.resize(n, RequestState::Waiting);
        s.parts_left.resize(n, 1);
        s.waiting_on
            .extend(program.requests.iter().map(|r| r.deps.len() as u32));
        s.targets.resize_with(n, Vec::new);
        let mut run = OperationRun {
            program,
            schema,
            arena,
            variables,
            root: Cell::Missing,
            remaining_requests: n,
            buffers: s,
        };
        if !program.vars.is_empty() || !program.blocks.is_empty() {
            run.read_variables();
        }
        run
    }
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
        variables: &CoercedVariables,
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
            self.run.program.kind.is_mutation() || errors,
            self.with_headers,
        );
        self.finalized = true;
    }

    /// Writes the response, with what plugins changed in `patches`. The errors of the nulls
    /// the writer finds go to `record` (the span and the error metric).
    pub(crate) fn finish(
        mut self,
        rejected: Option<&crate::pipeline::trie::Trie<'_>>,
        patches: Option<&crate::executor::projection::response::Patch>,
        response_header_sink: &ResponseHeaderSink,
        record: impl FnOnce(&[GraphQLError]),
    ) -> PlanExecutionOutput {
        let mutation = self.run.program.kind.is_mutation();
        let (body, error_count, nulls) =
            self.run.finish_masked(&self.extensions, rejected, patches);
        if !nulls.is_empty() {
            record(&null_errors(&nulls));
        }
        // what the client got: a null went up to `data` (or a plugin nulled it)
        let data_is_null = body.starts_with(b"{\"data\":null");
        summary::record(|s| s.set_partial_response(error_count > 0 && !data_is_null));
        if !self.finalized {
            cache_control::finalize(
                &mut self.response_headers,
                mutation || error_count > 0,
                self.with_headers,
            );
        } else if !nulls.is_empty() {
            // finalized before writing (the plugins' end hooks), so without the writer's errors
            cache_control::force_no_store(&mut self.response_headers);
        }
        response_header_sink.store(self.response_headers);
        PlanExecutionOutput {
            body,
            error_count,
            status_code: StatusCode::OK,
        }
    }
}

/// The writer's null errors (JSON objects, commas between them), parsed
#[cold]
fn null_errors(nulls: &[u8]) -> Vec<GraphQLError> {
    let mut list = Vec::with_capacity(nulls.len() + 2);
    list.push(b'[');
    list.extend_from_slice(nulls);
    list.push(b']');
    sonic_rs::from_slice(&list).unwrap_or_default()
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
    ) -> std::task::Poll<bool>
    + Send
    + 'a;

/// What a run that outlives the request handler starts from: a subscription's events, or the
/// later parts of a response with `@defer`
pub(crate) struct RunInputs {
    pub(crate) program: Arc<ExecutionProgram>,
    pub(crate) supergraph: SelectedSupergraph,
    pub(crate) shared_state: Arc<RouterSharedState>,
    pub(crate) connection_fingerprint: Option<ConnectionFingerprint>,
    pub(crate) request_extensions: Option<Vec<u8>>,
    /// `graphql.operation`. It stays open until the last part or event, like `graphql.execute`,
    /// and their errors go on it.
    pub(crate) operation_span: GraphQLOperationSpan,
    /// The fetches follow the subgraph budgets, and the actual cost is reported
    pub(crate) demand_control: Option<Arc<DemandControlExecutionContext>>,
    pub(crate) variable_payload: Arc<CoercedVariables>,
}

/// What an incremental (`@defer`) response runs with, owned by its stream
pub(crate) struct DeferRun {
    pub(crate) inputs: RunInputs,
    pub(crate) query_plan: Option<Vec<u8>>,
    pub(crate) format: IncrementalFormat,
    /// When the request times out: the parts still pending then fail
    pub(crate) deadline: Option<std::time::Instant>,
    /// Errors from before the run (authorization's and the plugins' filters'). They're masked
    /// as they go out.
    pub(crate) errors: Vec<GraphQLError>,
    /// The fields those errors are for, written as null whatever the run has
    pub(crate) rejected: Vec<Vec<crate::pipeline::execution::RejectedPathSegment>>,
    pub(crate) response_header_sink: ResponseHeaderSink,
    pub(crate) plugins: Option<crate::pipeline::execution::DeferredHookContext>,
    /// The root fields the router answers itself, see `OperationRun::answer_root`
    pub(crate) local: Option<Bytes>,
}

/// What a subscription needs to run the plan for each event, owned by the event stream
pub(crate) struct SubscriptionRun<F> {
    pub(crate) inputs: RunInputs,
    /// The subscription's request body, from [`subscription_request`]
    pub(crate) request: Vec<u8>,
    /// Writes the response of one event, with the trie of `rejected`
    pub(crate) finish: F,
    /// The paths authorization and the plugins' filters took out, every event leaves them out
    pub(crate) rejected: Vec<Vec<crate::pipeline::execution::RejectedPathSegment>>,
    /// What authorization and the plugins' filters left out, masked: every event has them
    pub(crate) errors: Vec<GraphQLError>,
}
