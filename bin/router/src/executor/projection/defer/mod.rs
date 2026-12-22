//! `@defer` parts. A deferred fragment's fields are layout entries under its block's condition
//! atom (`ExecutionProgram::blocks`), so the primary part is the usual write with those atoms
//! off. The writer (`projection::writer`) writes one part at a time: the entries whose innermost
//! block goes out in that part. Each object a fragment applies to (`ObjectLayout::anchors`) is
//! announced as a pending part.

use crate::executor::execution::error_masking::ErrorMaskingRuntime;
use crate::executor::execution::plan::OperationRun;
use crate::executor::json_writer::json_string;
use crate::executor::projection::response::{explained, failed_places, Found, Patch, Written};
use crate::executor::projection::writer::{PartWriter, Place};
use crate::executor::response::graphql_error::{GraphQLError, GraphQLErrorPathSegment as Seg};
use crate::fast_exec::program::{ExecutionProgram, Part};
use crate::pipeline::trie::{PathIndex, Trie};
use crate::query_planner::planner::schema::{TypeId, NONE};
use http::StatusCode;

mod delivery;
mod errors;
mod protocol;
mod repeat;
mod writer;
pub(crate) use self::errors::*;
use self::protocol::*;
use self::repeat::*;
pub(crate) use self::writer::*;

/// Which incremental delivery format the client asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum IncrementalFormat {
    /// `multipart/mixed;incrementalSpec=v0.2`, also used for SSE and WebSocket.
    #[default]
    Spec,
    /// `multipart/mixed;deferSpec=20220824`
    Legacy,
}

/// An object a deferred fragment applies to: one pending part
pub(crate) struct DeferInstance {
    pub(crate) block: u16,
    pub(super) path: Vec<Seg>,
    pub(super) layout: u32,
    pub(super) ty: TypeId,
    pub(super) first: u32,
    /// Where its object is in the rejected paths, `None` when nothing under it is
    pub(super) rejected_at: Option<PathIndex>,
    /// The objects it's in, from the root, its own last: a failed request that would have
    /// filled one of them explains a null in the part
    pub(super) objects: Vec<u32>,
}

impl DeferInstance {
    /// `[…]`
    pub(crate) fn write_path_json(&self, out: &mut Vec<u8>) {
        let _ = sonic_rs::to_writer(out, &self.path);
    }
}

/// A null where the type says non-null reached the part's own object, or an object an earlier
/// part sent: the part has no data. With the nulls it found on the way
pub(crate) struct Failed<'p>(Vec<Found<'p>>);

/// What a written part found: the parts it announced, and the nulls in non-null places and
/// invalid enum values it wrote
pub(crate) struct PartWriteResult<'p> {
    pub(crate) announced_parts: Vec<DeferInstance>,
    pub(crate) nulls: Vec<Found<'p>>,
}

const NULL_ERROR: &str = "Cannot return null for non-nullable field.";

/// An announced part that hasn't gone out, with the errors that go with it
struct Pending {
    id: u32,
    at: DeferInstance,
    errors: Vec<GraphQLError>,
}

/// A part going out: where its data is in the step's buffer, `None` when it went null
type Delivered = (Pending, Option<std::ops::Range<usize>>);

/// An incremental response between its parts: what's announced and not out yet, and the errors
/// waiting for their part.
pub(crate) struct Incremental<'a> {
    format: IncrementalFormat,
    /// Fields written as null whatever the run has: authorization's and plugin filters'
    pub(crate) rejected: Option<&'a Trie<'a>>,
    /// What plugins changed in the primary part's data: later parts follow it too
    patches: Option<Patch>,
    /// Reuse the data buffer between updates.
    part_data: Vec<u8>,
    pub(crate) primary_sent: bool,
    pub(crate) status: StatusCode,
    /// Merges `extensions` bodies into a part's `extensions` (true for the primary part)
    pub(crate) merge: Option<&'a Merge<'a>>,
    /// Bodies with `extensions` per part, and how many of the run's are taken
    extensions: Vec<Vec<(bytes::Bytes, u32, u32)>>,
    extensions_seen: u32,
    pending: Vec<Pending>,
    next_id: u32,
    /// With the request each came with, `None` for one from before the run
    primary_errors: Vec<(Option<u32>, GraphQLError)>,
    /// Fetch errors in arrival order, before the error hook. Pending objects only
    /// hold errors that have already gone through the hook. With the request each came with.
    waiting: Vec<(Part, u32, GraphQLError)>,
    /// Already hooked, but the parent hasn't announced these blocks yet.
    unplaced: Vec<(Part, GraphQLError)>,
    /// The requests' errors so far, for later nulls they explain. `None` without errors
    request_errors: Option<Box<RequestErrors>>,
    /// The next read needs no more answers.
    pub(crate) ready: bool,
    index: PartIndex,
    /// The parts written with data so far: (block, its object)
    went_out: rustc_hash::FxHashSet<(u16, u32)>,
    /// Errors of the parts out so far
    pub(crate) error_count: usize,
    /// Masking, applied as errors go out (after the plugins' hooks saw them)
    pub(crate) masking: Option<&'a ErrorMaskingRuntime>,
    /// Takes newly collected errors before plugin edits and masking.
    pub(crate) record: Option<&'a Record<'a>>,
}

/// What `Incremental::record` calls with the errors found
pub(crate) type Record<'a> = dyn Fn(&[GraphQLError]) + Sync + 'a;

/// Where plugins get a say, see `Incremental::step`
pub(crate) struct Hooks<'h, 'p> {
    /// Before the primary part goes out, with the run (plugins read its primary data), the
    /// primary fetches' errors (later parts' too) and `extensions` (empty for none), and whether
    /// more parts come. Gives the run back, with the errors and extensions left and what plugins
    /// changed in the data, `None` when a plugin answered instead: then nothing more goes out
    #[allow(clippy::type_complexity)]
    pub(crate) primary: &'h mut (dyn FnMut(
        &mut OperationRun<'p, 'p>,
        Vec<GraphQLError>,
        Vec<u8>,
        bool,
    ) -> Option<(Vec<GraphQLError>, Vec<u8>, Option<Patch>)>
                 + Send),
    pub(crate) error:
        &'h mut (dyn FnMut(GraphQLError, StatusCode) -> (GraphQLError, StatusCode) + Send),
}

pub(crate) type Merge<'a> = dyn Fn(&[(bytes::Bytes, u32, u32)], bool) -> Vec<u8> + Send + Sync + 'a;

impl<'a> Incremental<'a> {
    /// `errors`: the primary part's from before the run (authorization's)
    pub(crate) fn new(format: IncrementalFormat, blocks: usize, errors: Vec<GraphQLError>) -> Self {
        Incremental {
            format,
            rejected: None,
            patches: None,
            part_data: Vec::new(),
            merge: None,
            extensions: vec![Vec::new(); blocks + 1],
            extensions_seen: 0,
            primary_sent: false,
            status: StatusCode::OK,
            pending: Vec::new(),
            next_id: 0,
            primary_errors: errors.into_iter().map(|e| (None, e)).collect(),
            waiting: Vec::new(),
            unplaced: Vec::new(),
            request_errors: None,
            ready: false,
            index: PartIndex::default(),
            went_out: Default::default(),
            error_count: 0,
            masking: None,
            record: None,
        }
    }
}
