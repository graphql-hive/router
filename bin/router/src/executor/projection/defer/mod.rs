//! `@defer` parts. A deferred fragment's fields are layout entries under its block's condition
//! atom (`ExecutionProgram::blocks`), so the primary part is the usual writer with those atoms off. This
//! writer writes one part: the entries whose innermost block goes out in that part. Objects on
//! the way that an earlier part sent are walked for what this part adds below them. Each object
//! a fragment applies to (`ObjectLayout::anchors`) is announced as a pending part.

use crate::executor::execution::error_masking::ErrorMaskingRuntime;
use crate::executor::execution::plan::{OperationRun, PathSeg};
use crate::executor::operation_filter::PathSegment;
use crate::executor::projection::plan::layout::{Direct, EntryKind, FieldLayout, ObjectLayout};
use crate::executor::projection::response::{
    entry_cell, explained, failed_places, object_type, put, put_typename, write_leaf, Change,
    Found, Leaf, Patch, Written,
};
use crate::executor::response::graphql_error::{GraphQLError, GraphQLErrorPathSegment as Seg};
use crate::executor::response::storage::Cell;
use crate::fast_exec::program::{json_string, ExecutionProgram, Part};
use crate::pipeline::trie::{PathIndex, Trie};
use crate::query_planner::planner::schema::{TypeId, NONE};
use http::StatusCode;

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
    pub(crate) block: u16,
    path: Vec<Seg>,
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

    /// Sets key `d`'s bit. False when it was set already.
    #[inline(always)]
    fn insert(&mut self, d: usize) -> bool {
        let word = if self.wide.is_empty() {
            &mut self.word
        } else {
            &mut self.wide[d / 64]
        };
        let bit = 1 << (d & 63);
        let new = *word & bit == 0;
        *word |= bit;
        new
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
    /// The part being written
    part: Part,
    /// The parts written with data before this one: (block, its object)
    went_out: Option<&'r rustc_hash::FxHashSet<(u16, u32)>>,
    /// Where the writer is, from the root: the keys and list indexes on the way down
    path: smallvec::SmallVec<[PathSeg<'r>; 16]>,
    /// The parts nested in this one that it announced, only filled in when `announcing`
    found: Vec<DeferInstance>,
    /// Entries this part wrote so far. Only a deferred part counts them.
    owned: usize,
    /// The nulls in non-null places and the invalid enum values found so far. The ones still
    /// below the object being written are at the end.
    nulls: Vec<OpenNull<'p>>,
    /// The objects being written, from the root (where their cells start). Only kept when
    /// `announcing`.
    objects: Vec<u32>,
    /// Announce the parts nested in this one, see `announce`. The views that plugins and the
    /// cost read don't.
    announcing: bool,
    /// Every object gets its `__typename`, and nulls don't go up, see `typed_data`
    cost_shape: bool,
}

/// A null the part writer found, filled in while the writer goes back up
struct OpenNull<'p> {
    found: Found<'p>,
    /// The path length of the last object that added to it
    depth: usize,
    /// `found.field` won't change any more: it has been set, or the null is an invalid enum
    /// value, which has no field
    settled: bool,
}

/// Where the part writer's output and lists stood, see `PartWriter::rollback`
#[derive(Clone, Copy)]
struct Mark {
    out: usize,
    found: usize,
    nulls: usize,
    owned: usize,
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
    extensions_seen: usize,
    pending: Vec<Pending>,
    next_id: u32,
    primary_errors: Vec<GraphQLError>,
    /// Fetch errors in arrival order, before the error hook. Pending objects only
    /// hold errors that have already gone through the hook.
    waiting: Vec<(Part, GraphQLError)>,
    /// Already hooked, but the parent hasn't announced these blocks yet.
    unplaced: Vec<(Part, GraphQLError)>,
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
            primary_errors: errors,
            waiting: Vec::new(),
            unplaced: Vec::new(),
            ready: false,
            index: PartIndex::default(),
            went_out: Default::default(),
            error_count: 0,
            masking: None,
            record: None,
        }
    }
}
