//! `@defer` parts. A deferred fragment's fields are layout entries under its block's condition
//! atom (`ExecutionProgram::blocks`), so the primary part is the usual writer with those atoms off. This
//! writer writes one part: the entries whose innermost block goes out in that part. Objects on
//! the way that an earlier part sent are walked for what this part adds below them. Each object
//! a fragment applies to (`ObjectLayout::anchors`) is announced as a pending part.

use crate::executor::execution::error_masking::ErrorMaskingRuntime;
use crate::executor::execution::plan::{write_cell_raw, OperationRun};
use crate::executor::operation_filter::PathSegment;
use crate::executor::projection::plan::layout::{EntryKind, FieldLayout, ObjectLayout, NO_DUP};
use crate::executor::projection::response::{
    entry_key, explained, failed_places, object_type, put, valid_enum, Change, Found, Patch, W,
};
use crate::executor::response::graphql_error::{GraphQLError, GraphQLErrorPathSegment as Seg};
use crate::executor::response::storage::Cell;
use crate::fast_exec::program::{json_string, ExecutionProgram, NO_FIELD};
use crate::pipeline::trie::{PathIndex, Trie};
use crate::query_planner::planner::schema::{TypeId, NONE};

mod delivery;
mod errors;
mod protocol;
mod writer;
pub(crate) use self::errors::*;
use self::protocol::*;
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
    pub(crate) block: u32,
    /// Its path, as JSON array items with a comma before each
    pub(crate) path: Vec<u8>,
    layout: u32,
    ty: TypeId,
    first: u32,
    /// Where its object is in the rejected paths, `None` when nothing under it is
    rejected_at: Option<PathIndex>,
    /// The objects it's in, from the root, its own last: a failed request that would have
    /// filled one of them explains a null in the part
    objects: Vec<u32>,
}

impl DeferInstance {
    /// `[…]`
    pub(crate) fn write_path_json(&self, out: &mut Vec<u8>) {
        out.push(b'[');
        if self.path.len() > 1 {
            out.extend_from_slice(&self.path[1..]);
        }
        out.push(b']');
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

/// A bit per repeated key of an object. More than 64 of them: a bit per key in a vector (rare,
/// so it allocates)
struct WrittenKeys {
    word: u64,
    wide: Vec<u64>,
}

impl WrittenKeys {
    fn new(dups: u16) -> Self {
        let wide = if dups > 64 {
            vec![0u64; (dups as usize).div_ceil(64)]
        } else {
            Vec::new()
        };
        WrittenKeys { word: 0, wide }
    }

    fn has(&self, d: usize) -> bool {
        let word = if self.wide.is_empty() {
            self.word
        } else {
            self.wide[d / 64]
        };
        word & (1 << (d & 63)) != 0
    }

    fn set(&mut self, d: usize) {
        let word = if self.wide.is_empty() {
            &mut self.word
        } else {
            &mut self.wide[d / 64]
        };
        *word |= 1 << (d & 63);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldDelivery {
    /// This part writes it
    Owned,
    /// An earlier part wrote it: an object is walked for what this part adds under it
    Sent,
    Skip,
}

struct PartWriter<'r, 'p, 's> {
    run: &'r OperationRun<'p, 's>,
    /// Fields written as null whatever the run has: authorization's and plugin filters'
    rejected: Option<&'r Trie<'r>>,
    /// The part being written, `NONE` for the primary one
    ctx: u32,
    /// The parts written with data before this one: (block, its object)
    went_out: Option<&'r rustc_hash::FxHashSet<(u32, u32)>>,
    path: Vec<u8>,
    found: Vec<DeferInstance>,
    /// Entries this part wrote so far
    owned: usize,
    nulls: Vec<Found<'p>>,
    /// Per null: the depth of the last object that added to it, and whether it has its field.
    /// The ones still below the object being written are at the end
    open: Vec<(u16, bool)>,
    /// The next null is one a plugin or authorization put there: not this writer's to explain
    forced: bool,
    /// An earlier part wrote null above here (a non-null field of its came back null): this
    /// part goes up to the nullable place that null stopped at and writes nothing there
    gone: bool,
    /// The objects being written, from the root (where their cells start)
    objects: Vec<u32>,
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
    /// The parts' data of a step, then the writer's path: kept, so a part allocates nothing
    datas: Vec<u8>,
    path: Vec<u8>,
    pub(crate) primary_sent: bool,
    /// Merges `extensions` bodies into a part's `extensions` (true for the primary part)
    pub(crate) merge: Option<&'a Merge<'a>>,
    /// Bodies with `extensions` per part, and how many of the run's are taken
    extensions: Vec<Vec<(bytes::Bytes, u32, u32)>>,
    extensions_seen: usize,
    pending: Vec<Pending>,
    next_id: u32,
    primary_errors: Vec<GraphQLError>,
    /// Fetch errors in arrival order, before the error hook. Pending objects only
    /// hold errors that have already gone through the hook.
    waiting: Vec<(u32, GraphQLError)>,
    /// Already hooked, but the parent hasn't announced these blocks yet.
    unplaced: Vec<(u32, GraphQLError)>,
    /// Per part, the step it was first seen ready at: parts ready at the same step go out
    /// together
    ready_at: Vec<u64>,
    steps: u64,
    /// The parts written with data so far: (block, its object)
    went_out: rustc_hash::FxHashSet<(u32, u32)>,
    /// Errors of the parts out so far
    pub(crate) error_count: usize,
    /// Masking, applied as errors go out (after the plugins' hooks saw them)
    pub(crate) masking: Option<&'a ErrorMaskingRuntime>,
    /// Takes newly collected errors before plugin edits and masking.
    pub(crate) record: Option<&'a Record<'a>>,
}

/// What `Incremental::record` calls with the errors found
pub(crate) type Record<'a> = dyn Fn(&[GraphQLError]) + Sync + 'a;

/// Where part `p` (a block, `NONE` for the primary part) keeps things
fn slot(p: u32) -> usize {
    if p == NONE {
        0
    } else {
        p as usize + 1
    }
}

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
    /// The primary part's own errors, before they're written: their status is the response's
    pub(crate) own: &'h mut (dyn FnMut(Vec<GraphQLError>) -> Vec<GraphQLError> + Send),
    /// A later part's errors, before they're written
    pub(crate) errors: &'h mut (dyn FnMut(Vec<GraphQLError>) -> Vec<GraphQLError> + Send),
}

pub(crate) type Merge<'a> = dyn Fn(&[(bytes::Bytes, u32, u32)], bool) -> Vec<u8> + Send + Sync + 'a;

impl<'a> Incremental<'a> {
    /// `errors`: the primary part's from before the run (authorization's)
    pub(crate) fn new(format: IncrementalFormat, blocks: usize, errors: Vec<GraphQLError>) -> Self {
        Incremental {
            format,
            rejected: None,
            patches: None,
            datas: Vec::new(),
            path: Vec::new(),
            merge: None,
            extensions: vec![Vec::new(); blocks + 1],
            extensions_seen: 0,
            primary_sent: false,
            pending: Vec::new(),
            next_id: 0,
            primary_errors: errors,
            waiting: Vec::new(),
            unplaced: Vec::new(),
            ready_at: vec![u64::MAX; blocks + 1],
            steps: 0,
            went_out: Default::default(),
            error_count: 0,
            masking: None,
            record: None,
        }
    }
}

impl DeferInstance {
    fn path_values(&self) -> Vec<Seg> {
        let mut json = Vec::new();
        self.write_path_json(&mut json);
        sonic_rs::from_slice(&json).unwrap_or_default()
    }
}
