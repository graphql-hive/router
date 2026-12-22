//! What the executor runs: built once per operation from the planner's plan and printed requests.
//!
//! - **Store classes**: every object in the response is a block of cells of its class. A class
//!   is a set of the client's selection sets (hash-consed by the planner, so a fragment spread in
//!   100 places is one), with every response key any of them or any fetch writes there. Classes
//!   are merged when one parsed object has to fit both places (a batched alias at several
//!   paths), and their children with the same key along with them.
//! - **Requests**: the printed texts, ready to send, their dependencies, conditions, and for
//!   entity requests per alias the paths to the entity targets and how to write their
//!   representations.
//! - **Client layouts**: how to write the client response, see `executor/projection/plan/layout.rs`.

use crate::executor::projection::plan::layout::{Children, LayoutBufs, ObjectLayout};
use crate::query_planner::planner::cond::{self, RunWhen};
use crate::query_planner::planner::lex::FxMap;
use crate::query_planner::planner::op::{Op, Sel, Span};
use crate::query_planner::planner::plan::{typed_alias, FragRef, Plan, SelectionKind};
use crate::query_planner::planner::plan_nodes::CustomScalarPaths;
use crate::query_planner::planner::print::{KeyStep, Request as Printed};
use crate::query_planner::planner::schema::{KeySel, Schema, TypeId, LIST_SHIFT, NONE};
use crate::query_planner::state::supergraph_state::{OperationKind, SupergraphState};

mod classes;
mod conditions;
mod requests;
mod reuse;
mod text;
mod waits;
pub use self::text::*;

pub const NO_FIELD: u16 = u16::MAX;
/// No type set: a step that keeps every object
pub const NO_SET: u32 = u32::MAX;
pub const NO_CLASS: u32 = u32::MAX;
/// A condition that never holds (`@include(if: false)`, or `$a` and `!$a`)
pub const NEVER: u32 = u32::MAX;

pub struct ExecutionProgram {
    pub classes: Vec<StoreClass>,
    /// Slots of the parser's next-key guesses, see `StoreClass::guesses`
    pub guesses: u32,
    pub widths: Vec<u16>,
    pub root_class: u32,
    pub requests: Vec<RequestTemplate>,
    /// Some request has @fromContext values: a root query's answer merged at a few places gets
    /// its own nested objects at each (as `Alias::copy_shared` does for entities)
    pub has_ctx: bool,
    pub layouts: Vec<ObjectLayout>,
    /// For an object field (`EntryKind::Object`): the layout per concrete type of its value
    pub children: Vec<Children>,
    pub root_layout: u32,
    pub root_ty: TypeId,
    /// The operation's variables, by id
    pub vars: Vec<Var>,
    /// Conditions, each a list of atoms that all have to hold. Condition 0 has none, so it
    /// always holds.
    pub conds: Vec<Box<[Atom]>>,
    /// Enum values, by the id of an enum leaf's `EntryKind::Enum`
    pub enums: Vec<Box<[Box<[u8]>]>>,
    pub kind: OperationKind,
    /// The root type's name, for `RequestKind::Root` requests
    pub root_type: Box<str>,
    /// Type names a step keeps (an abstract type's objects, or one object type)
    pub type_sets: Vec<Box<[Box<[u8]>]>>,
    /// Type sets of `FieldLayout::type_guard`, sorted
    pub guards: Vec<Box<[TypeId]>>,
    /// Size of the last client response, to size the next one's buffer
    pub output_hint: std::sync::atomic::AtomicU32,
    /// The `@defer` fragments, parents before their children. Empty without `@defer`.
    pub blocks: Vec<DeferBlock>,
    /// Per condition, the innermost block among its atoms, `Primary` when it has none. Empty
    /// without `@defer`.
    pub innermost_blocks: Vec<Part>,
    /// The requests each block's part waits for. A request that isn't listed is the primary
    /// part's. A request listed for several blocks goes with the first.
    pub deferred_requests: Box<[RequestBlock]>,
    /// Where the names of the written fields authorization or a plugin's filter took out
    /// start in the planned text, sorted. The actual cost leaves them out.
    pub masked: Box<[u32]>,
}

/// One part of a condition.
///
/// Atoms sort variables first and blocks by id, and blocks are made after their parents, so
/// a condition's innermost block is its last atom (see `innermost`).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Atom {
    /// Variable `id` (an index into `ExecutionProgram::vars`) has to be `want`.
    Var { id: u16, want: bool },
    /// The fields of `@defer` block `id` (an index into `ExecutionProgram::blocks`) are only
    /// in the primary part when that block isn't deferred.
    Deferred(u16),
}

// The run checks every atom of every condition per request, and plans keep a few hundred.
const _: () = assert!(std::mem::size_of::<Atom>() == 4);

/// Which part of an incremental response something goes out in.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Part {
    Primary,
    /// The part of `@defer` block `id` (an index into `ExecutionProgram::blocks`). A program has
    /// at most 32767 blocks, see `too_large`.
    Deferred(u16),
}

// Runs keep one per block, plans one per condition.
const _: () = assert!(std::mem::size_of::<Part>() == 4);

impl Part {
    /// Where the part keeps its things in a per-part list: the primary part first, then the
    /// blocks in order.
    pub fn slot(self) -> usize {
        match self {
            Part::Primary => 0,
            Part::Deferred(block) => block as usize + 1,
        }
    }
}

/// A request that a block's part waits for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RequestBlock {
    pub request: u32,
    pub block: u32,
}

/// A `@defer` fragment where it's written: the same fragment under another block is another
/// block
pub struct DeferBlock {
    /// The part it's nested in
    pub parent: Part,
    pub frag: FragRef,
    pub label: Option<Box<str>>,
    /// `if: $var`: deferred only when the variable is true
    pub var: Option<u16>,
    /// The conditions it sits under, one per place it's written: it's in the response when
    /// one holds
    pub conds: Vec<u32>,
}

impl DeferBlock {
    /// Whether its `if:` defers it, `value` reading a variable (`None`: null, or missing with
    /// no default)
    pub fn deferred(&self, value: impl Fn(u16) -> Option<bool>) -> bool {
        self.var.is_none_or(|v| defers_when(value(v)))
    }
}

/// What `@defer(if:)` means: deferred unless it's false. True, null, a variable missing with
/// no default, and no `if:` at all defer.
pub fn defers_when(value: Option<bool>) -> bool {
    value != Some(false)
}

/// The most variables a program can have, and the most `@defer` blocks.
const MAX_ATOMS: usize = 32767;

impl ExecutionProgram {
    /// What doesn't fit the program's u16 ids and lengths (cells, key positions, key
    /// lengths, variables, layout entries), `None` when everything does. Built with `as u16`,
    /// so a program this returns `Some` for has wrapped around and can't run: `build_for`
    /// checks it.
    pub fn too_large(&self) -> Option<&'static str> {
        // `NO_FIELD` (u16::MAX) is taken: one less than that
        let max = NO_FIELD as usize - 1;
        if self.classes.iter().any(|c| c.keys.len() > max) {
            return Some("more than 65534 fields on one object");
        }
        let long = |k: &Key| k.quoted_key.len() > u16::MAX as usize;
        if self.classes.iter().any(|c| c.keys.iter().any(long)) {
            return Some("a field or alias longer than 65533 characters");
        }
        // Variables and `@defer` blocks are each capped at 32767.
        if self.vars.len() > MAX_ATOMS {
            return Some("more than 32767 variables");
        }
        if self.blocks.len() > MAX_ATOMS {
            return Some("more than 32767 @defer fragments");
        }
        if self.layouts.iter().any(|l| l.entries.len() > max) {
            return Some("more than 65534 fields on one object");
        }
        None
    }
}

pub struct Var {
    pub name: Box<str>,
    /// `$name` with quotes, as a JSON key: `"name":`
    pub json_key: Box<[u8]>,
    /// The default when it's a literal boolean, for conditions
    pub default_bool: Option<bool>,
    /// One the router works out (`SelectionKind::NoneOf`): true unless all of these (variable id,
    /// wanted value) hold. The client doesn't send it.
    pub none_of: Option<Box<[(u16, bool)]>>,
    /// `none_of` made by `@defer(if:)`: a `@defer` variable sent as null reads as true in it
    pub defer_none: bool,
}

impl Var {
    /// The client's variable `name`
    pub fn new(name: &str) -> Self {
        Self {
            name: name.into(),
            json_key: json_key(name),
            default_bool: None,
            none_of: None,
            defer_none: false,
        }
    }
}

pub struct StoreClass {
    /// The cell of each key, by position
    pub keys: Box<[Key]>,
    /// The cell of `__typename`, `NO_FIELD` when there's none
    pub typename: u16,
    /// Where the class's slots start in the parser's next-key guesses (`keys.len() + 1` slots)
    pub guesses: u32,
}

pub struct Key {
    /// The key with its quotes (`name()` is the inside)
    pub quoted_key: Box<[u8]>,
    /// Length of the key with its quotes
    pub quoted: u16,
    /// The first (up to) 8 bytes of the quoted key, little endian
    pub prefix: u64,
    /// The quoted key and its colon, when that fits 16 bytes, 0 otherwise
    pub key_colon: u128,
    /// Select just the key and colon from a 16-byte input window.
    pub key_mask: u128,
    /// The class of objects under it, `NO_CLASS` for a leaf
    pub child: u32,
    /// Its cell: its own position, or for a field the planner aliased per type (`key__Type`)
    /// the cell of the key it stands for
    pub cell: u16,
}

impl Key {
    pub(crate) fn new(name: &str, child: u32, cell: usize) -> Key {
        let quoted = text::quoted(name);
        let mut prefix = [0u8; 8];
        let n = quoted.len().min(8);
        prefix[..n].copy_from_slice(&quoted[..n]);
        let mut key_colon = 0u128;
        let mut key_mask = 0u128;
        if quoted.len() < 16 {
            let mut kc = [0u8; 16];
            kc[..quoted.len()].copy_from_slice(&quoted);
            kc[quoted.len()] = b':';
            key_colon = u128::from_le_bytes(kc);
            key_mask = u128::MAX >> (8 * (15 - quoted.len()));
        }
        Key {
            quoted: quoted.len() as u16,
            quoted_key: quoted,
            prefix: u64::from_le_bytes(prefix),
            key_colon,
            key_mask,
            child,
            cell: cell as u16,
        }
    }

    /// Response keys are GraphQL names: the quotes are all there is to strip
    pub fn name(&self) -> &str {
        std::str::from_utf8(&self.quoted_key[1..self.quoted_key.len() - 1])
            .expect("a key is made from a str")
    }

    /// The cell of the key called `name` in `keys`, `NO_FIELD` when there's none. A per-type
    /// alias key sits after the class's own keys, so its position isn't its cell: it points at
    /// the cell of the key it stands for.
    pub fn cell_in(keys: &[Key], name: &str) -> u16 {
        // bytes, not `name()`: no UTF-8 check per key compared
        let name = name.as_bytes();
        keys.iter()
            .find(|k| &k.quoted_key[1..k.quoted_key.len() - 1] == name)
            .map_or(NO_FIELD, |k| k.cell)
    }
}

/// When a request, an alias or a representation runs: when any of these conditions (ids into
/// `ExecutionProgram::conds`) holds. Read it with `get`.
///
/// It's stored as an `Option`, `None` for always and an empty list for never, because a
/// `RunWhen` of a boxed slice takes 24 bytes instead of 16, in every template of a cached plan.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RunConditions(Option<Box<[u32]>>);

const _: () = assert!(std::mem::size_of::<RunConditions>() == 16);

impl RunConditions {
    pub const ALWAYS: RunConditions = RunConditions(None);

    pub fn new(when: RunWhen<Vec<u32>>) -> Self {
        match when {
            RunWhen::Always => RunConditions(None),
            RunWhen::Never => RunConditions(Some(Box::new([]))),
            RunWhen::AnyOf(ids) => RunConditions(Some(ids.into())),
        }
    }

    #[inline]
    pub fn get(&self) -> RunWhen<&[u32]> {
        match self.0.as_deref() {
            None => RunWhen::Always,
            Some([]) => RunWhen::Never,
            Some(ids) => RunWhen::AnyOf(ids),
        }
    }

    pub fn is_always(&self) -> bool {
        self.0.is_none()
    }
}

pub struct RequestTemplate {
    pub sg: u16,
    pub sg_name: Box<str>,
    /// `{"query":"<the text>","variables":{`
    pub body_prefix: Box<[u8]>,
    /// The operation's variables the text uses
    pub vars: Box<[u16]>,
    /// Requests that have to be done first
    pub deps: Box<[u32]>,
    /// Requests waiting for this one
    pub dependents: Box<[u32]>,
    /// Size of the last body sent, to size the next one
    pub last_body_size: std::sync::atomic::AtomicU32,
    /// Where the answer has custom scalars, kept as sent when a plugin's hook reads and
    /// changes it (`scalar_paths`); worked out the first time a request runs with plugins
    pub scalar_paths: std::sync::OnceLock<Option<Box<CustomScalarPaths>>>,
    pub when: RunConditions,
    /// The class `data` is read with
    pub class: u32,
    pub kind: RequestKind,
    /// Where it merges, as errors name it (`users.@.reviews`); `None` at the root
    pub affected_path: Option<Box<str>>,
    /// A root request: the root cells its fields fill. In a mutation the next one only goes
    /// when these didn't make `data` null; a failed one explains the nulls under them.
    pub root_cells: Box<[u16]>,
    /// An entity request with @fromContext values: how it goes out when they make several
    /// groups of entities
    pub ctx: Option<Box<CtxReq>>,
}

impl RequestTemplate {
    /// The operation it sends, out of `body_prefix`
    pub(crate) fn query_text(&self) -> Option<String> {
        #[derive(serde::Deserialize)]
        struct Head {
            query: String,
        }
        let mut json = self.body_prefix.to_vec();
        json.extend_from_slice(b"}}");
        let head: Head = sonic_rs::from_slice(&json).ok()?;
        Some(head.query)
    }
}

/// One entry of `CtxReq::by_type`: the request as it goes out for the entities of one type
pub struct TypeSplit {
    /// The type's name, quoted
    pub type_name: Box<[u8]>,
    /// The request head (`{"query":…,"variables":{`) with only that type's parts
    pub head: Box<[u8]>,
    /// The variables it declares, as indexes into the alias's
    pub vars: Box<[u16]>,
}

// the program is cached: the same size as the tuple it replaced
const _: () = assert!(std::mem::size_of::<TypeSplit>() == 48);

/// Most waves of @fromContext groups one request carries.
/// Limit each batch so its response class can be compiled ahead of time.
pub const GROUP_WAVES: usize = 64;

/// How an entity request with @fromContext values goes out. Each alias's entities are
/// grouped by their values; wave `w` takes every alias's group `w` (an alias out of groups
/// sends no entities and null values). One wave is the plain request. More go in one request
/// with a copy of the aliases, variables and fragments per wave, `_{w}` added to their names:
/// `_entities_3:_entities(representations:$representations_3)`.
pub struct CtxReq {
    /// A variable is non-null, so a wave can't leave it null: one plain request per wave
    pub one_per_wave: bool,
    /// Most waves one request carries, `GROUP_WAVES` or fewer when the subgraph limits its
    /// aliases (each wave has a copy of every alias)
    pub waves_per_request: usize,
    /// `data` of a request with copies: alias `a` of copy `k` at key `k * aliases + a`
    pub class: u32,
    /// The operation's own variable definitions, the same in every copy
    pub shared: Box<str>,
    /// The copied parts, `\u{1}` where the wave number goes
    pub defs: Box<str>,
    pub fields: Box<str>,
    pub frags: Box<str>,
    /// One alias with non-null variables and several types: per type (quoted name), the
    /// request head (`{"query":…,"variables":{`) with only that type's parts, and the variables
    /// it declares (indexes into the alias's). A null for another type's variable would fail
    /// the request.
    pub by_type: Box<[TypeSplit]>,
    /// The forwarded operation name, for the text with copies
    pub name: Option<Box<str>>,
}

impl CtxReq {
    /// The text with copies for waves `0..n`
    pub fn text(&self, n: usize) -> String {
        let mut s = String::with_capacity(
            16 + n * (self.defs.len() + self.fields.len() + self.frags.len() + 8),
        );
        s.push_str("query");
        if let Some(name) = &self.name {
            s.push(' ');
            s.push_str(name);
        }
        s.push('(');
        s.push_str(&self.shared);
        let mut first = self.shared.is_empty();
        for w in 0..n {
            if !first {
                s.push(',');
            }
            first = false;
            push_wave(&mut s, &self.defs, w);
        }
        s.push_str("){");
        for w in 0..n {
            if w > 0 {
                s.push(' ');
            }
            push_wave(&mut s, &self.fields, w);
        }
        s.push('}');
        for w in 0..n {
            push_wave(&mut s, &self.frags, w);
        }
        s
    }
}

impl ExecutionProgram {
    /// The custom scalar paths of request `index`'s answer, for a plugin's hook that reads it
    pub fn scalar_paths(&self, index: u32, s: &SupergraphState) -> Option<&CustomScalarPaths> {
        let r = &self.requests[index as usize];
        r.scalar_paths
            .get_or_init(|| {
                let text = r.query_text()?;
                let doc = crate::query_planner::planner::doc::parse_printed(&text).ok()?;
                let root = match r.kind {
                    RequestKind::Root => Some(&*self.root_type),
                    RequestKind::Query(_) => Some(s.query_type),
                    RequestKind::Entities(_) => None,
                };
                let mut paths =
                    crate::query_planner::planner::plan_nodes::custom_scalar_paths_for_document(
                        &doc, root, s,
                    )
                    .filter(|paths| !paths.is_empty())?;
                paths.group_suffixed = root.is_none();
                Some(Box::new(paths))
            })
            .as_deref()
    }

    /// Request `index` sends the operation's mutation fields: APQ doesn't retry it with the
    /// full text. Its entity calls and root queries merged at a path are queries.
    pub fn sends_mutation(&self, index: u32) -> bool {
        self.kind.is_mutation() && matches!(self.requests[index as usize].kind, RequestKind::Root)
    }

    /// Request `index` is the subscription itself, the others fetch for its events
    pub fn is_subscription(&self, index: u32) -> bool {
        self.kind == OperationKind::Subscription
            && matches!(self.requests[index as usize].kind, RequestKind::Root)
    }
}

pub enum RequestKind {
    /// Its `data` merges into the root object
    Root,
    /// A root query merged in at the objects at a path
    Query(Path),
    Entities(Box<[Alias]>),
}

pub struct Alias {
    /// The representations variable, `"representations":`
    pub var_key: Box<[u8]>,
    /// Its cell in `data`'s class
    pub field: u16,
    pub when: RunConditions,
    pub paths: Box<[Path]>,
    /// The class of the entities (and of every entity target)
    pub class: u32,
    /// Per type an entity target can have: what its representation holds
    pub reps: Box<[RepresentationTemplate]>,
    /// Entities already in the response the alias copies instead of asking for
    pub reuse: Option<Box<Reuse>>,
    /// @fromContext values, per path (empty when there are none): the entities are sent in
    /// one request per distinct set of values
    pub ctx: Box<[Box<[CtxVar]>]>,
    /// In a request with several aliases, `affectedPath` of the alias's errors: its path,
    /// when it has one. With one alias the request's own `affected_path` is it.
    pub affected: Option<Box<str>>,
    /// An entity that lands at a few places gets its own copy of its nested objects at each
    /// one after the first: other requests write under them differently per place (other
    /// aliases, `@fromContext` values), one shared object would take the last write only
    pub copy_shared: bool,
}

/// A @fromContext argument's variable: read at an ancestor of each entity
pub struct CtxVar {
    /// `"name":`
    pub json_key: Box<[u8]>,
    /// The ancestor: after this many steps of the alias's path (the path's length: the entity)
    pub depth: u16,
    /// Steps from the ancestor to the value, one list per way to it (`... on` parts): the first
    /// that leads somewhere wins, null when none does
    pub sources: Box<[Path]>,
    /// Its type is non-null
    pub non_null: bool,
}

/// An entity target whose representation matches an object at one of the sources is the same
/// entity with the same inputs: the fields the alias asks for are copied from that object, and
/// the target isn't sent.
pub struct Reuse {
    /// The cells the alias fills in its entity targets
    pub copy: Box<[u16]>,
    pub sources: Box<[ReuseSource]>,
}

/// Objects filled by a fetch the alias's request waits for (directly or through others), so
/// they're in by the time it goes
pub struct ReuseSource {
    pub path: Path,
    /// `__typename`'s cell at the source
    pub typename: u16,
    /// `Alias::reps`, read at the source
    pub reps: Box<[Box<[RepresentationField]>]>,
    /// The cells copied, in `Reuse::copy` order
    pub copy: Box<[u16]>,
}

pub type Path = Box<[Step]>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Step {
    /// Keep only objects whose type is in this set first (`ExecutionProgram::type_sets`), `NO_SET`: all
    pub on: u32,
    /// The cell of the field
    pub field: u16,
}

pub struct RepresentationTemplate {
    /// The entity target types it's for (sorted)
    pub types: Box<[TypeId]>,
    /// Their names
    pub names: Box<[Box<[u8]>]>,
    pub fields: Box<[RepresentationField]>,
    /// When its entities are asked anything (its types' parts can be switched off)
    pub when: RunConditions,
    /// `"Name"` written as `__typename` instead of the object's own: the subgraph has the
    /// type as an interface object and knows only the interface. Empty: the object's own
    pub send_as: Box<[u8]>,
}

/// `... on T` fields in a key
#[derive(Clone)]
pub struct OnType {
    /// The object types they're written for, sorted
    pub types: Box<[TypeId]>,
    pub fields: Box<[RepresentationField]>,
}

// the program is cached: the same size as the tuple it replaced
const _: () = assert!(std::mem::size_of::<OnType>() == 32);

#[derive(Clone)]
pub struct RepresentationField {
    /// `"name":`, as written into the representation
    pub json_key: Box<[u8]>,
    /// Its cell in the object read
    pub field: u16,
    /// Where else it may be, read when `field` is missing: where the planner aliased it per
    /// type (`Plan::apart_tags`). Each has its own `fields` below, laid out as that key's
    pub fallbacks: Box<[RepresentationField]>,
    /// Fields of an object value, empty for a leaf
    pub fields: Box<[RepresentationField]>,
    /// Per type of an object value: more fields (`... on T` in a key)
    pub on: Box<[OnType]>,
    /// Write `__typename` of the object value first
    pub typename: bool,
    /// A `@requires` field: sent as `null` when it's missing or null. A key field that's
    /// missing leaves the entity out, the subgraph can't find it without; a null one is sent.
    pub nullable: bool,
}

// ---------------------------------------------------------------------------------------------

/// What a program is built with
#[derive(Clone, Copy, Default)]
pub struct CompileOptions {
    /// entity aliases copy entities the response already has (`traffic_shaping.entity_reuse`)
    pub entity_reuse: bool,
    /// `@defer` fragments make parts; without it (`@defer` turned off) they're plain fragments
    pub defer: bool,
    /// also return the reuse each alias got as response paths (`build_described`)
    pub describe_reuse: bool,
}

/// An operation too large for a program: what doesn't fit its u16 ids and lengths
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgramTooLarge(pub &'static str);

/// The program with `@defer`, for tests and benchmarks: panics when it's too large
pub fn build(s: &Schema, p: &Plan, requests: &[Printed]) -> ExecutionProgram {
    let opts = CompileOptions {
        defer: true,
        ..Default::default()
    };
    build_for(s, p, requests, opts).expect("the operation fits a program")
}

/// `build`, with entity aliases copying entities the response already has
/// (`traffic_shaping.entity_reuse`)
pub fn build_with_reuse(s: &Schema, p: &Plan, requests: &[Printed]) -> ExecutionProgram {
    let opts = CompileOptions {
        entity_reuse: true,
        defer: true,
        ..Default::default()
    };
    build_for(s, p, requests, opts).expect("the operation fits a program")
}

/// The program of the plan `p` and its printed `requests`. Fails when the operation doesn't
/// fit one: its ids would have wrapped around.
pub fn build_for(
    s: &Schema,
    p: &Plan,
    requests: &[Printed],
    opts: CompileOptions,
) -> Result<ExecutionProgram, ProgramTooLarge> {
    let (program, _) = build_inner(s, p, requests, opts);
    match program.too_large() {
        Some(what) => Err(ProgramTooLarge(what)),
        None => Ok(program),
    }
}

/// `build_with_reuse` without `@defer`, plus the reuse each alias got as response paths, for
/// showing it in a plan (the node addon)
pub fn build_described(
    s: &Schema,
    p: &Plan,
    requests: &[Printed],
) -> Result<(ExecutionProgram, Vec<DescribedReuse>), ProgramTooLarge> {
    let opts = CompileOptions {
        entity_reuse: true,
        defer: false,
        describe_reuse: true,
    };
    let (program, described) = build_inner(s, p, requests, opts);
    match program.too_large() {
        Some(what) => Err(ProgramTooLarge(what)),
        None => Ok((program, described)),
    }
}

/// A step of a reuse source
pub struct SourceStep {
    pub response_key: Box<str>,
    /// The type condition it's under, if any
    pub on: Option<Box<str>>,
    /// How many lists deep the field is
    pub list_depth: u8,
}

/// An alias's `Reuse` in response terms
pub struct DescribedReuse {
    pub request: u32,
    pub alias: u32,
    /// The entity type the copied fields are on
    pub ty: Box<str>,
    /// Per source, its steps
    pub sources: Vec<Vec<SourceStep>>,
    /// The copied fields
    pub copy: Vec<CopiedField>,
}

/// A field entity reuse copies
pub struct CopiedField {
    pub response_key: Box<str>,
    pub field_name: Box<str>,
}

/// The request and alias a fetch went to
#[derive(Clone, Copy, Default)]
struct FetchAt {
    request: u32,
    alias: u32,
}

fn build_inner(
    s: &Schema,
    p: &Plan,
    requests: &[Printed],
    opts: CompileOptions,
) -> (ExecutionProgram, Vec<DescribedReuse>) {
    let mut b = Builder::new(s, p);
    b.has_defer &= opts.defer;
    b.describe = opts.describe_reuse;
    // never in mutations: a root field may change what an earlier one returned
    b.reuse = opts.entity_reuse && !p.op.mutation;
    b.client_classes();
    let entity_classes = b.request_classes(requests);
    // the request and alias each fetch went to, fetches in plan order
    let mut fetch_owner = vec![FetchAt::default(); p.fetches.len()];
    for (ri, r) in requests.iter().enumerate() {
        for (ai, a) in r.aliases.iter().enumerate() {
            for &f in &a.fetches {
                fetch_owner[f as usize] = FetchAt {
                    request: ri as u32,
                    alias: ai as u32,
                };
            }
        }
    }
    for (f, at) in fetch_owner.iter().enumerate() {
        let r = &requests[at.request as usize];
        b.fetch_keys(f as u32, &r.aliases[at.alias as usize].keys, &r.pieces);
    }
    b.finish_classes();
    let mut reqs = b.requests(requests, &fetch_owner, &entity_classes);
    let has_ctx = reqs.iter().any(|r| r.ctx.is_some());
    requests::mark_copy_shared(&mut reqs, has_ctx);
    let root_type = p.root_ty();
    let root_class = b.final_class(0);
    let root_layout = b.layout(b.root_group, root_class, root_type);
    let described = std::mem::take(&mut b.described);
    // the containers go back, empty, for the next build on this thread
    let mut scratch = std::mem::take(&mut b.scratch);
    scratch.clear();
    SCRATCH.set(Some(scratch));
    let innermost_blocks = if b.blocks.is_empty() {
        Vec::new()
    } else {
        b.conds.iter().map(|c| innermost(c)).collect()
    };
    let mut classes = std::mem::take(&mut b.classes_out);
    let mut guesses = 0;
    for c in classes.iter_mut() {
        c.guesses = guesses;
        guesses += c.keys.len() as u32 + 1;
    }
    let mut program = ExecutionProgram {
        masked: masked_fields(p.op),
        guesses,
        widths: classes.iter().map(|c| c.keys.len() as u16).collect(),
        classes,
        root_class,
        has_ctx,
        requests: reqs,
        layouts: b.layouts,
        children: b.children,
        root_layout,
        root_ty: root_type,
        vars: b.vars,
        conds: b.conds,
        enums: b.enums,
        kind: if p.op.mutation {
            OperationKind::Mutation
        } else if p.op.subscription {
            OperationKind::Subscription
        } else {
            OperationKind::Query
        },
        root_type: s.type_name(root_type).into(),
        type_sets: std::mem::take(&mut b.type_sets),
        guards: std::mem::take(&mut b.guards),
        output_hint: Default::default(),
        innermost_blocks,
        deferred_requests: deferred_requests(p, requests, &b.blocks),
        blocks: std::mem::take(&mut b.blocks),
    };
    if !program.deferred_requests.is_empty() {
        waits::wait_for_writers(s, p, requests, &mut program);
    }
    (program, described)
}

/// Which blocks each deferred request is for. The planner defers fewer fragments than are
/// written (none at the root, say), so a planned block goes to every block of its fragment
/// under a match of its parent. And it plans a selection written twice the same way once, for
/// the first fragment in it: a fragment written like that one, where the request puts its
/// data, is for it too. `waits` adds the blocks that read a request's fields another way.
fn deferred_requests(p: &Plan, requests: &[Printed], blocks: &[DeferBlock]) -> Box<[RequestBlock]> {
    let mut out = Vec::new();
    for (i, r) in requests.iter().enumerate() {
        if r.defer == NONE {
            continue;
        }
        let fetches: Vec<u32> = r
            .aliases
            .iter()
            .flat_map(|a| a.fetches.iter().copied())
            .collect();
        push_matching_blocks(&mut out, p, blocks, i as u32, r.defer, &fetches);
    }
    // A block that reads a sibling's list waits for its request too. It comes after the
    // sibling's own entries, so the request's errors stay with the sibling.
    for &(planned_defer, f) in &p.defer_reads {
        let Some(i) = requests
            .iter()
            .position(|r| r.aliases.iter().any(|a| a.fetches.contains(&f)))
        else {
            continue;
        };
        push_matching_blocks(&mut out, p, blocks, i as u32, planned_defer, &[f]);
    }
    out.into()
}

/// Adds `request` for every block that planned defer `planned_defer` is for.
fn push_matching_blocks(
    out: &mut Vec<RequestBlock>,
    p: &Plan,
    blocks: &[DeferBlock],
    request: u32,
    planned_defer: u32,
    fetches: &[u32],
) {
    for block in 0..blocks.len() as u32 {
        let entry = RequestBlock { request, block };
        if block_matches(p, blocks, block, planned_defer, fetches) && !out.contains(&entry) {
            out.push(entry);
        }
    }
}

/// Whether `block` is one that planned defer `planned_defer` is for, see `deferred_requests`.
fn block_matches(
    p: &Plan,
    blocks: &[DeferBlock],
    block: u32,
    planned_defer: u32,
    fetches: &[u32],
) -> bool {
    let planned = &p.defers[planned_defer as usize];
    let frag = blocks[block as usize].frag;
    let planned_frag = FragRef::unpack(planned.inline);
    if frag != planned_frag && !(same_written(p, frag, planned_frag) && on_path(p, frag, fetches)) {
        return false;
    }
    if planned.parent == NONE {
        return true;
    }
    let mut ancestor = blocks[block as usize].parent;
    while let Part::Deferred(a) = ancestor {
        if block_matches(p, blocks, a as u32, planned.parent, fetches) {
            return true;
        }
        ancestor = blocks[a as usize].parent;
    }
    false
}

/// A written fragment with no block of its own that's written like `planned`'s
fn same_written(p: &Plan, frag: FragRef, planned: FragRef) -> bool {
    // the comparison first: it turns nearly every pair away, and there can be many defers
    written_alike(p.op, frag, planned)
        && !p.defers.iter().any(|d| FragRef::unpack(d.inline) == frag)
}

/// Two fragments written the same way, compared as the planner compares selections: same
/// tokens (labels aside, see `same_dirs`), and the same fragment for spreads
pub(crate) fn written_alike(op: &Op, x: FragRef, y: FragRef) -> bool {
    match (x, y) {
        (FragRef::Spread(x), FragRef::Spread(y)) => {
            let (a, b) = (&op.spreads[x as usize], &op.spreads[y as usize]);
            a.frag == b.frag && same_dirs(op.text(a.dirs), op.text(b.dirs))
        }
        (FragRef::Inline(x), FragRef::Inline(y)) => {
            let (a, b) = (&op.inlines[x as usize], &op.inlines[y as usize]);
            op.set_sig[a.set as usize] == op.set_sig[b.set as usize]
                && same_dirs(op.text(a.dirs), op.text(b.dirs))
                && a.cond.map(|c| op.text(c)) == b.cond.map(|c| op.text(c))
        }
        _ => false,
    }
}

/// Same directives on two fragments, as far as fetching goes: a label only names the
/// fragment in the response, so `@defer(label: "x")` and `@defer(label: "y")` fetch the same
fn same_dirs(a: &str, b: &str) -> bool {
    use crate::query_planner::planner::op::same_tokens;
    if same_tokens(a, b) {
        return true;
    }
    bare_defer(a) && bare_defer(b) && defer_dir(a).map(|d| d.1) == defer_dir(b).map(|d| d.1)
}

/// Is written fragment `frag` on the way to where one of `fetches` puts its data: in a
/// selection at that path or above it. Another fragment written the same way elsewhere isn't
fn on_path(p: &Plan, frag: FragRef, fetches: &[u32]) -> bool {
    fetches.iter().any(|&f| {
        let segs = p.paths.segments(p.fetches[f as usize].path);
        let keys: Vec<u32> = segs.iter().map(|s| s.0).collect();
        along(p.op, p.op.root, &keys, frag)
    })
}

/// Is `frag` in `set`, or below it by response keys `keys`, through fragments
fn along(op: &Op, set: u32, keys: &[u32], frag: FragRef) -> bool {
    op.set(set).iter().any(|&sel| match sel {
        Sel::Field(fid) => {
            let f = &op.fields[fid as usize];
            keys.first() == Some(&f.key) && along(op, f.set, &keys[1..], frag)
        }
        Sel::Inline(i) => {
            FragRef::Inline(i) == frag || along(op, op.inlines[i as usize].set, keys, frag)
        }
        Sel::Spread(sp) => {
            if FragRef::Spread(sp) == frag {
                return true;
            }
            let fragment = op.spreads[sp as usize].frag;
            fragment != NONE && along(op, op.frags[fragment as usize].set, keys, frag)
        }
    })
}

/// A leaf field of a selection, as matched for entity reuse: by key, name and arguments
struct Leaf<'a> {
    key: &'a str,
    name: u32,
    args: &'a str,
    /// resolved by the fetch's subgraph itself, not through `@provides`
    owned: bool,
}

/// Objects a fetch fills: where, of which types, with which leaf fields
struct Position<'a> {
    /// the position it's under, `NONE` for the fetch's own path (`Positions::segs`)
    parent: u32,
    /// its own step: response key and type condition
    seg: (&'a str, TypeId),
    /// how many lists deep its field is
    list: u8,
    possible: &'a [TypeId],
    /// the selection's first node and type, for its leaves when asked
    first: u32,
    ret: TypeId,
    sg: u16,
    /// range into `Positions::leaves`, once asked
    leaves: Option<(u32, u32)>,
}

/// Where entity reuse copies objects from: everything a fetch fills, or only the objects at
/// an entity fetch's own path (the planner keeps apart only entity fetches a later one copies
/// from)
#[derive(Clone, Copy)]
enum Source {
    Whole(u32),
    OwnPath(u32),
}

impl Source {
    /// The fetch it reads
    fn fetch(self) -> u32 {
        match self {
            Source::Whole(f) | Source::OwnPath(f) => f,
        }
    }
}

/// A response path: response keys and type conditions
type Segs<'a> = Box<[(&'a str, TypeId)]>;

/// A fetch's positions, their paths and leaves in shared lists
#[derive(Default)]
struct Positions<'a> {
    at: Vec<Position<'a>>,
    /// the fetch's own path, above every position
    segs: Vec<(&'a str, TypeId)>,
    /// how many lists deep each of `segs` is
    seg_lists: Vec<u8>,
    leaves: Vec<Leaf<'a>>,
    /// own-path slots only: the parent fetch's position at the same path (`Some(None)` when
    /// it has none), once asked
    parent_at: Option<Option<u32>>,
}

impl<'a> Positions<'a> {
    /// Position `i` and the ones above it, up to the fetch's own path. `NONE` has none.
    fn ancestors(&self, i: usize) -> impl Iterator<Item = &Position<'a>> {
        let first = (i != NONE as usize).then(|| &self.at[i]);
        std::iter::successors(first, |p| {
            (p.parent != NONE).then(|| &self.at[p.parent as usize])
        })
    }

    /// The steps of the response path to position `i`, from `i` up
    fn steps_up(&self, i: usize) -> impl Iterator<Item = (&'a str, TypeId)> + '_ {
        (self.ancestors(i).map(|p| p.seg)).chain(self.segs.iter().rev().copied())
    }

    /// The response path to position `i`: the fetch's path, then each position down to it
    fn path(&self, i: usize) -> Box<[(&'a str, TypeId)]> {
        let mut path: Vec<_> = self.steps_up(i).collect();
        path.reverse();
        path.into()
    }

    /// `path`'s list depths
    fn lists(&self, i: usize) -> Vec<u8> {
        let mut lists: Vec<u8> = (self.ancestors(i).map(|p| p.list))
            .chain(self.seg_lists.iter().rev().copied())
            .collect();
        lists.reverse();
        lists
    }

    /// Whether position `i` here and `j` in `b` sit at the same response path, without
    /// building either
    fn same_path(a: &Self, i: usize, b: &Self, j: usize) -> bool {
        a.steps_up(i).eq(b.steps_up(j))
    }
}

/// The builder's own containers (none of them ends up in the program), kept per thread
/// between builds so a build doesn't allocate them again
#[derive(Default)]
pub(crate) struct Scratch {
    classes: Vec<StoreClassBuilder>,
    set_lists: FxMap<Vec<u32>, u32>,
    /// class of each path node, NO_CLASS until asked
    path_class: Vec<u32>,
    walked: rustc_hash::FxHashSet<(u32, u32)>,
    /// final class id of each root class
    final_ids: Vec<u32>,
    cond_ids: FxMap<Vec<Atom>, u32>,
    pub(crate) groups: FxMap<Vec<(u32, u32)>, u32>,
    pub(crate) group_list: Vec<Vec<(u32, u32)>>,
    /// per selection set, the first set written the same way (`canon`)
    pub(crate) canon_sets: Vec<u32>,
    pub(crate) canon_ids: FxMap<u32, u32>,
    /// layouts by (group, class, field type): one per place in the response, shared by every
    /// concrete type there
    pub(crate) layout_ids: FxMap<(u32, u32, TypeId), u32>,
    pub(crate) guard_ids: FxMap<Box<[TypeId]>, u32>,
    /// `narrow`'s answers by (field type, type set, type condition)
    pub(crate) narrowed: FxMap<(TypeId, u32, TypeId), Option<u32>>,
    /// `group_types`' place mask per type
    pub(crate) type_masks: Vec<u64>,
    /// child lists by (group, class, field type)
    pub(crate) children_ids: FxMap<(u32, u32, TypeId), u32>,
    /// type of each type condition, by where it starts in the text
    pub(crate) cond_types: FxMap<u32, TypeId>,
    /// per key id, a scratch index while one class groups its keys, else u32::MAX
    key_group_index: Vec<u32>,
    pub(crate) enum_ids: FxMap<TypeId, u32>,
    type_set_ids: FxMap<TypeId, u32>,
    /// per path node, its store step and the class under it, found once
    path_steps: Vec<Option<(Step, u32)>>,
    /// Final class id to the builder root that already indexes its keys.
    class_roots: Vec<u32>,
    /// `group_types`' types with places
    pub(crate) types_with_places: Vec<u32>,
    chain: Vec<u32>,
    /// `replay_keys`' class stack
    key_stack: Vec<u32>,
    /// `layout`'s buffers, kept as they are between builds. Boxed: taking one and putting it
    /// back moves a pointer, not seven vectors.
    #[allow(clippy::vec_box)]
    pub(crate) layout_bufs: Vec<Box<LayoutBufs>>,
}

impl Scratch {
    /// Empties every container but keeps its memory
    fn clear(&mut self) {
        let Scratch {
            classes,
            set_lists,
            path_class,
            walked,
            final_ids,
            cond_ids,
            groups,
            group_list,
            canon_sets,
            canon_ids,
            layout_ids,
            guard_ids,
            narrowed,
            type_masks,
            children_ids,
            cond_types,
            key_group_index,
            enum_ids,
            type_set_ids,
            path_steps,
            class_roots,
            types_with_places,
            chain,
            key_stack,
            // each `layout` clears its own when it takes one
            layout_bufs: _,
        } = self;
        classes.clear();
        set_lists.clear();
        path_class.clear();
        walked.clear();
        final_ids.clear();
        cond_ids.clear();
        groups.clear();
        group_list.clear();
        canon_sets.clear();
        canon_ids.clear();
        layout_ids.clear();
        guard_ids.clear();
        narrowed.clear();
        type_masks.clear();
        children_ids.clear();
        cond_types.clear();
        key_group_index.clear();
        enum_ids.clear();
        type_set_ids.clear();
        path_steps.clear();
        class_roots.clear();
        types_with_places.clear();
        chain.clear();
        key_stack.clear();
    }
}

thread_local! {
    // keeps the biggest build's capacity per thread: memory traded for build time
    static SCRATCH: std::cell::Cell<Option<Box<Scratch>>> = const { std::cell::Cell::new(None) };
}

struct StoreClassBuilder {
    /// union-find parent (itself for a root)
    parent: u32,
    /// (key, child class or NO_CLASS), in the order seen
    keys_and_children: Vec<(u32, u32)>,
    /// (key, alias) of fields the planner aliased per type, see `SelectionKind::Typed`
    aliases: Vec<(u32, u32)>,
}

pub(crate) struct Builder<'a, 's, 'o> {
    pub(crate) s: &'a Schema<'s>,
    p: &'a Plan<'s, 'o>,
    pub(crate) op: &'a Op<'o>,
    /// response key names, by key id
    key_names: Vec<std::borrow::Cow<'a, str>>,
    key_ids: FxMap<std::borrow::Cow<'a, str>, u32>,
    /// (class, key) -> its place in `keys_and_children`, for classes with more than
    /// `KEY_SCAN` keys (fewer are scanned)
    key_index: FxMap<(u32, u32), u32>,
    /// Containers that only live while the program is built, see `Scratch`
    pub(crate) scratch: Box<Scratch>,
    pub(crate) classes_out: Vec<StoreClass>,
    vars: Vec<Var>,
    conds: Vec<Box<[Atom]>>,
    root_group: u32,
    pub(crate) layouts: Vec<ObjectLayout>,
    /// type sets entries are kept to (`FieldLayout::type_guard`), 0 for none
    pub(crate) guards: Vec<Box<[TypeId]>>,
    /// Some escaped field is asked for only on some object types (`Plan::unit_objs`): reps
    /// may need splitting per object type
    objs_narrowed: bool,
    pub(crate) children: Vec<Children>,
    pub(crate) enums: Vec<Box<[Box<[u8]>]>>,
    type_sets: Vec<Box<[Box<[u8]>]>>,
    reuse: bool,
    /// Record each alias's reuse in response terms too (`build_described`)
    describe: bool,
    described: Vec<DescribedReuse>,
    /// per `Builder::slot`, the object positions a source fills (entity reuse), found when
    /// first asked
    positions: Vec<Option<Positions<'a>>>,
    /// The operation has `@defer` (then sets aren't shared by content, see `canon`)
    pub(crate) has_defer: bool,
    pub(crate) blocks: Vec<DeferBlock>,
    block_ids: FxMap<(FragRef, Part), u32>,
}

impl<'a, 's, 'o> Builder<'a, 's, 'o> {
    fn new(s: &'a Schema<'s>, p: &'a Plan<'s, 'o>) -> Self {
        let op = p.op;
        let mut vars = op
            .vars
            .iter()
            .map(|&(name, def)| {
                let name = op.text(name).trim_start_matches('$');
                let def = op.text(def);
                let default_bool = def.split_once('=').and_then(|(_, d)| match d.trim() {
                    "true" => Some(true),
                    "false" => Some(false),
                    _ => None,
                });
                Var {
                    default_bool,
                    ..Var::new(name)
                }
            })
            .collect::<Vec<_>>();
        // a `@defer(if: $v)` defers unless `$v` says false: not sent means true
        if p.has_defer_if() {
            let dirs = op.inlines.iter().map(|i| i.dirs);
            for d in dirs.chain(op.spreads.iter().map(|sp| sp.dirs)) {
                let Some((_, Some(v))) = defer_dir(op.text(d)) else {
                    continue;
                };
                if let Some(var) = vars.iter_mut().find(|x| &*x.name == v) {
                    var.default_bool.get_or_insert(true);
                }
            }
        }
        // the router's own variables, right after the client's: the printer numbers them so
        for (k, atoms) in p.nones.iter().enumerate() {
            let id = |name: &str| {
                let at = op
                    .vars
                    .iter()
                    .position(|&(n, _)| op.text(n).trim_start_matches('$') == name);
                // not declared: never true, like `var_id`'s
                at.map_or(u16::MAX, |i| i as u16)
            };
            let name = crate::query_planner::planner::cond::none_var(op, k as u32);
            vars.push(Var {
                none_of: Some(atoms.iter().map(|a| (id(a.var), a.want)).collect()),
                defer_none: p.defer_nones[k],
                ..Var::new(name)
            });
        }
        // the builder's own maps, sized from the plan so they don't grow step by step (none of
        // them stays in the program)
        let nodes = p.nodes.len();
        let sets = op.sets.len();
        let mut sc = SCRATCH.take().unwrap_or_default();
        sc.path_class.resize(p.paths.nodes.len(), NO_CLASS);
        sc.walked.reserve(nodes);
        sc.groups.reserve(sets);
        sc.canon_sets.resize(op.sets.len(), NONE);
        sc.canon_ids.reserve(sets);
        sc.layout_ids.reserve(sets);
        sc.children_ids.reserve(sets);
        sc.path_steps.resize(p.paths.nodes.len(), None);
        let mut b = Builder {
            s,
            p,
            op,
            key_names: Vec::new(),
            key_ids: map(op.fields.len()),
            key_index: FxMap::default(),
            scratch: sc,
            classes_out: Vec::new(),
            vars,
            conds: vec![Box::new([])],
            root_group: 0,
            layouts: Vec::new(),
            guards: vec![Box::new([])],
            objs_narrowed: p.unit_objs.values().any(|o| !o.is_empty()),
            children: Vec::new(),
            enums: Vec::new(),
            type_sets: Vec::new(),
            reuse: false,
            describe: false,
            described: Vec::new(),
            positions: Vec::new(),
            has_defer: crate::query_planner::planner::print::has_defer(op.src),
            blocks: Vec::new(),
            block_ids: FxMap::default(),
        };
        b.scratch.cond_ids.insert(Vec::new(), 0);
        // the op's keys first, so an op key id is its key id here too
        // borrowed: no copy of the names
        for &name in &op.keys.names {
            b.insert_key(std::borrow::Cow::Borrowed(name));
        }
        b.root_group = b.group(&[(op.root, 0)]);
        b
    }
}

/// A `__schema` or `__type` field, as written
pub(crate) fn is_introspection(op: &Op, fid: u32) -> bool {
    matches!(
        op.text(op.fields[fid as usize].name_span),
        "__schema" | "__type"
    )
}

fn map<K, V>(n: usize) -> FxMap<K, V> {
    FxMap::with_capacity_and_hasher(n, Default::default())
}

/// Where the names of the fields authorization or a plugin's filter took out start in the
/// text, sorted: `ExecutionProgram::masked`
fn masked_fields(op: &Op) -> Box<[u32]> {
    let mut masked: Vec<u32> = (op.fields.iter().zip(&op.masked))
        .filter(|(_, &out)| out)
        .map(|(f, _)| f.name_span.0)
        .collect();
    masked.sort_unstable();
    masked.into()
}

/// The innermost block among a condition's atoms, `Primary` when it has none. Blocks are made
/// after their parents and atoms are sorted, so it's the last atom.
pub fn innermost(atoms: &[Atom]) -> Part {
    match atoms.last() {
        Some(&Atom::Deferred(block)) => Part::Deferred(block),
        _ => Part::Primary,
    }
}

/// The `@defer` of a fragment's directives
struct DeferArgs<'t> {
    label: Option<Box<str>>,
    /// The `if:` variable
    if_var: Option<&'t str>,
    /// `@defer` is the only one of `@defer`, `@include` and `@skip` there
    alone: bool,
}

#[cfg(test)]
mod tests {
    // `innermost` reads a condition's block from its last atom, so blocks sort after variables
    #[test]
    fn blocks_sort_after_variables() {
        use super::Atom;
        let var = Atom::Var {
            id: u16::MAX,
            want: true,
        };
        assert!(var < Atom::Deferred(0));
        let mut atoms = vec![Atom::Deferred(3), var, Atom::Deferred(1)];
        atoms.sort_unstable();
        assert_eq!(atoms.last(), Some(&Atom::Deferred(3)));
    }

    #[test]
    fn uses_var_skips_strings() {
        use super::text::uses_var;
        assert!(uses_var("{f(a:$x)}", "x"));
        assert!(!uses_var("{f(a:$xy)}", "x"));
        assert!(!uses_var(r#"{f(a:"$x")}"#, "x"));
        assert!(!uses_var(r#"{f(a:"\"$x")}"#, "x"));
        assert!(!uses_var(r#"{f(a:"""$x""")}"#, "x"));
        assert!(uses_var(r#"{f(a:"$y",b:$x)}"#, "x"));
    }

    #[test]
    fn json_string_escapes() {
        let mut out = Vec::new();
        super::json_string(&mut out, "a\"b\\c\nd\u{1}e");
        assert_eq!(out, b"\"a\\\"b\\\\c\\nd\\u0001e\"");
        out.clear();
        super::json_string(&mut out, "plain");
        assert_eq!(out, b"\"plain\"");
        // escapes past the first 8-byte chunks, and a tail shorter than a chunk
        out.clear();
        super::json_string(&mut out, "query { a(x: \"long value\") \\ }\t é");
        assert_eq!(
            out,
            "\"query { a(x: \\\"long value\\\") \\\\ }\\t é\"".as_bytes()
        );
    }

    #[test]
    fn keys_only_fetch_runs_with_the_one_needing_it() {
        use crate::query_planner::planner::{op, plan, print, schema};
        let sdl = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/fixture/tests/testing.supergraph.graphql"
        ))
        .unwrap();
        let s = schema::load(Box::leak(sdl.into_boxed_str())).unwrap();
        // `info` only fetches the key `cost` needs, and `cost` only runs with `$b0`
        let q = "query($b0: Boolean!) { products { price @include(if: $b0) { amount } id } }";
        let o = op::parse(q, &s).unwrap();
        let p = plan::plan(&s, &o);
        let reqs = print::requests(&p);
        let program = super::build(&s, &p, &reqs);
        // an entity request's conditions are its aliases'
        let when = |sg: &str| {
            let r = program.requests.iter().find(|r| &*r.sg_name == sg).unwrap();
            match &r.kind {
                super::RequestKind::Entities(aliases) => !aliases[0].when.is_always(),
                _ => !r.when.is_always(),
            }
        };
        assert!(!when("store"));
        assert!(when("info"));
        assert!(when("cost"));
    }

    #[test]
    fn from_context_fetches_take_no_part_in_reuse() {
        use crate::query_planner::planner::{op, plan, print, schema};
        let sdl = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/fixture/tests/context-entity-reuse.supergraph.graphql"
        ))
        .unwrap();
        let s = schema::load(Box::leak(sdl.into_boxed_str())).unwrap();
        // `related` reads the store's currency, so what's under it is only good for that store:
        // `target.name` never copies the `name`s it fetched
        let q = "{ store { featured { related { id name link { target { id name } } } } } }";
        let o = op::parse(q, &s).unwrap();
        let p = plan::plan_with(&s, &o, true);
        let reqs = print::requests(&p);
        let program = super::build_with_reuse(&s, &p, &reqs);
        let mut entity_requests = 0;
        for r in program.requests.iter() {
            let super::RequestKind::Entities(aliases) = &r.kind else {
                continue;
            };
            entity_requests += 1;
            assert!(aliases.iter().all(|a| a.reuse.is_none()), "{}", r.sg_name);
        }
        assert!(entity_requests >= 2, "{entity_requests}");
    }

    #[test]
    fn defer_args_read_by_token() {
        use super::{bare_defer, defer_dir};
        let d =
            |t: &str| defer_dir(t).map(|(l, v)| (l.map(|l| l.to_string()), v.map(str::to_string)));
        assert_eq!(d("@defer"), Some((None, None)));
        assert_eq!(d("@defer(label: null)"), Some((None, None)));
        assert_eq!(
            d(r#"@defer(label: "a)b")"#),
            Some((Some("a)b".into()), None))
        );
        assert_eq!(
            d(r#"@defer(label: "a\"b")"#),
            Some((Some("a\"b".into()), None))
        );
        assert_eq!(d("@defer(if: $label)"), Some((None, Some("label".into()))));
        assert_eq!(
            d(r#"@defer(label: "if: false", if: $d)"#),
            Some((Some("if: false".into()), Some("d".into())))
        );
        assert_eq!(d("@defer(if: false)"), None);
        assert_eq!(d("@skip(if: $defer)"), None);
        assert!(bare_defer(r#"@defer(label: "@x")"#));
        assert!(!bare_defer("@defer @skip(if: $s)"));
        assert!(!bare_defer("@defer(if: false)"));
    }
}
